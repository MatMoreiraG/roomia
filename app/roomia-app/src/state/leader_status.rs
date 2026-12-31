//! The parts of a Claude Code status report shown in the leader pane, the idle-leader alarm, and
//! whether a chat message may be submitted in the leader's terminal ([`Readiness`]).

use std::{
    fs,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use roomia_core::chat::{
    ChatKind, ChatParseState,
    transcript::{line_start, read_transcript},
};
use serde_json::Value;

use super::leader_chat::LEADER_JOB;

/// Watches for a leader that ended its turn and left mail unread. A CLI keeps drawing while a
/// turn or a tool call is open, so a terminal that prints nothing is taken as an ended turn.
#[derive(Clone, Copy, Debug, Default)]
pub struct IdleMail {
    /// The terminal's output counter at the last observation.
    reads: u64,
    /// Since when the terminal is quiet with mail waiting.
    since: Option<Instant>,
}

impl IdleMail {
    /// Takes one poll's reading and returns whether to show the notice: `waiting` mail and no
    /// terminal output for `delay`. A zero `delay` turns the notice off.
    pub fn observe(&mut self, reads: u64, waiting: bool, now: Instant, delay: Duration) -> bool {
        let printed = reads != self.reads;
        self.reads = reads;
        if !waiting || delay.is_zero() {
            self.since = None;
            return false;
        }
        if printed {
            self.since = None;
        }
        let since = *self.since.get_or_insert(now);
        now.saturating_duration_since(since) >= delay
    }
}

/// How long the conversation and the input must stay unchanged before a message is submitted. A
/// running turn redraws its spinner or its clock at least once a second.
pub const SETTLE: Duration = Duration::from_millis(1500);
/// A screen that did not settle in this long is taken as a running turn.
pub const SETTLE_LIMIT: Duration = Duration::from_secs(5);

/// One row of the terminal, without trailing blanks.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ScreenRow {
    pub text: String,
    /// The row with its dim cells blank. Claude Code draws the hint of an empty input dim.
    pub solid: String,
}

/// What the terminal of a Claude Code leader shows.
#[derive(Clone, Debug, Default)]
pub struct ClaudeScreen {
    pub rows: Vec<ScreenRow>,
    pub title: String,
    /// The program asked for bracketed paste. Without it a line break would submit.
    pub bracketed_paste: bool,
}

/// The state of Claude Code's input box.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InputBox {
    /// Not on screen, or not in a form known here: a dialog, a menu or another view covers it.
    Hidden,
    Empty,
    /// The text in it, without whitespace.
    Typed(String),
}

impl ClaudeScreen {
    /// The rows of the input box: its first row and the rule that closes it. The box is a `❯`
    /// and a no-break space between two rules; a menu's `❯` has a plain space.
    fn input_rows(&self) -> Option<(usize, usize)> {
        let rule = |row: &ScreenRow| row.text.starts_with("───");
        let first = self.rows.iter().rposition(|row| {
            row.solid
                .strip_prefix('❯')
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('\u{a0}'))
        })?;
        if !rule(self.rows.get(first.checked_sub(1)?)?) {
            return None;
        }
        let end = first + self.rows[first..].iter().position(rule)?;
        Some((first, end))
    }

    pub fn input(&self) -> InputBox {
        let Some((first, end)) = self.input_rows().filter(|_| self.bracketed_paste) else {
            return InputBox::Hidden;
        };
        let text: String = self.rows[first..end]
            .iter()
            .map(|row| squash(&row.solid))
            .collect();
        match text.strip_prefix('❯').unwrap_or(&text) {
            "" => InputBox::Empty,
            text => InputBox::Typed(text.to_owned()),
        }
    }

    /// Whether Claude Code says that a turn runs: a braille spinner in the title, or its hint.
    pub fn turn_running(&self) -> bool {
        self.title
            .starts_with(|c| matches!(c, '\u{2800}'..='\u{28ff}'))
            || self
                .rows
                .iter()
                .any(|row| row.text.to_lowercase().contains("esc to interrupt"))
    }

    /// The conversation and the input. The status line below them may keep a clock of its own.
    fn settling_rows(&self) -> &[ScreenRow] {
        let end = self.input_rows().map_or(self.rows.len(), |(_, end)| end);
        &self.rows[..end]
    }
}

/// `text` without whitespace, so wrapping and indentation do not matter.
fn squash(text: &str) -> String {
    text.chars().filter(|c| !c.is_whitespace()).collect()
}

/// Whether the input box holds `message` and nothing else. Claude Code folds a long paste.
pub fn holds_message(typed: &str, message: &str) -> bool {
    typed == squash(message)
        || (typed.starts_with("[Pastedtext#")
            && typed.ends_with(']')
            && typed.matches('[').count() == 1)
}

/// Why a message is left for the person to submit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Uncertain {
    /// A dialog, a menu or another view covers the input.
    Covered,
    /// The input already has text.
    Typed,
    /// A turn is running.
    Running,
    /// The message would run as a `/`, `!` or `#` command.
    Command,
    /// The message was placed, but the input does not show just that message.
    NotShown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    /// Look again shortly.
    Wait,
    Submit,
    ByHand(Uncertain),
}

/// Decides from successive screens whether a message may be submitted. Only an empty input under
/// a conversation that stands still allows it.
#[derive(Debug, Default)]
pub struct Readiness {
    started: Option<Instant>,
    /// The last rows seen and since when they stand still.
    still: Option<(Vec<ScreenRow>, Instant)>,
}

impl Readiness {
    pub fn observe(&mut self, screen: &ClaudeScreen, message: &str, now: Instant) -> Decision {
        if screen.input() == InputBox::Hidden {
            return Decision::ByHand(Uncertain::Covered);
        }
        if screen.turn_running() {
            return Decision::ByHand(Uncertain::Running);
        }
        if screen.input() != InputBox::Empty {
            return Decision::ByHand(Uncertain::Typed);
        }
        if message.trim_start().starts_with(['/', '!', '#']) {
            return Decision::ByHand(Uncertain::Command);
        }
        let started = *self.started.get_or_insert(now);
        let rows = screen.settling_rows();
        match &self.still {
            Some((seen, since)) if seen == rows => {
                if now.saturating_duration_since(*since) >= SETTLE {
                    return Decision::Submit;
                }
            }
            _ => self.still = Some((rows.to_vec(), now)),
        }
        if now.saturating_duration_since(started) >= SETTLE_LIMIT {
            return Decision::ByHand(Uncertain::Running);
        }
        Decision::Wait
    }
}

/// How far a chat message to the leader got.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MessageStage {
    /// Looking at the terminal, or submitting.
    Sending,
    /// Not placed yet: it goes into the input once nothing covers it.
    Held,
    /// In the terminal's input, for the person to submit.
    Placed(Uncertain),
    /// The session's transcript has the message.
    Acknowledged,
    /// It may have been submitted, but the transcript does not show it.
    Unconfirmed,
    /// Nothing reached the terminal's input.
    NotSent(String),
}

impl MessageStage {
    /// Whether no other message may start yet.
    pub fn busy(&self) -> bool {
        matches!(self, Self::Sending | Self::Held)
    }
}

/// Looks for a message in what a session's transcript gains from now on. Blocking.
pub struct TranscriptWatch {
    path: PathBuf,
    /// The file's length at the start; reading begins at the first whole record after it.
    from: u64,
    offset: Option<u64>,
    parse: ChatParseState,
}

impl TranscriptWatch {
    pub fn new(path: PathBuf) -> Self {
        // Claude Code creates the file with its first record.
        let from = fs::symlink_metadata(&path).map_or(0, |metadata| metadata.len());
        Self {
            path,
            from,
            offset: None,
            parse: ChatParseState::new(LEADER_JOB),
        }
    }

    /// Whether a prompt recorded since the last call is `message`, or ends with it when it was
    /// placed after other text (`appended`).
    pub fn gained(&mut self, message: &str, appended: bool) -> bool {
        let offset = match self.offset {
            Some(offset) => offset,
            None => match line_start(&self.path, self.from) {
                Ok(Some(start)) => start,
                _ => return false,
            },
        };
        let Ok(chunk) = read_transcript(&self.path, &mut self.parse, offset) else {
            return false;
        };
        self.offset = Some(chunk.next_offset);
        let message = squash(message);
        chunk.items.iter().any(|item| match &item.kind {
            ChatKind::LeaderMessage { text } => {
                let text = squash(text);
                text == message || (appended && text.ends_with(&message))
            }
            _ => false,
        })
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct LeaderStatus {
    /// A session change can arrive before Claude reports its transcript path.
    reported_session: Option<String>,
    /// The conversation file of the reporting session (see [`session_transcript`]).
    pub transcript: Option<PathBuf>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub context: ContextReading,
    pub five_hour: Option<Usage>,
}

impl LeaderStatus {
    pub fn parse(json: &[u8]) -> Option<Self> {
        let input: Value = serde_json::from_slice(json).ok()?;
        let status = Self {
            reported_session: text(&input["session_id"]),
            transcript: session_transcript(&input),
            model: text(&input["model"]["display_name"]),
            effort: text(&input["effort"]["level"]),
            context: ContextReading::parse(&input["context_window"]),
            five_hour: Usage::from_json(&input["rate_limits"]["five_hour"]["used_percentage"]),
        };
        (status.reported_session.is_some()
            || status.model.is_some()
            || status.effort.is_some()
            || status.context != ContextReading::default()
            || status.five_hour.is_some())
        .then_some(status)
    }

    /// Only a session with a verified path can receive a message.
    pub fn session_id(&self) -> Option<&str> {
        self.transcript.as_ref()?;
        self.reported_session.as_deref()
    }

    /// A status update may omit the path. Keep it only for the same session.
    pub fn follow_path<'a>(&'a self, previous: Option<&'a Path>) -> Option<&'a Path> {
        if self.transcript.is_some() {
            return self.transcript.as_deref();
        }
        let path = previous?;
        self.reported_session
            .as_deref()
            .is_none_or(|id| path.file_stem().and_then(|stem| stem.to_str()) == Some(id))
            .then_some(path)
    }

    /// The meter's figure: the share of the model's context window in use.
    pub fn context_text(&self) -> Option<String> {
        Some(format!("{}%", self.context.usage?.percent))
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ContextReading {
    pub used: Option<u64>,
    pub window: Option<u64>,
    pub usage: Option<Usage>,
}

impl ContextReading {
    fn parse(context: &Value) -> Self {
        let used = context["total_input_tokens"].as_u64();
        let window = context["context_window_size"]
            .as_u64()
            .filter(|size| *size > 0);
        // Claude may report a percentage of the auto-compact window. Prefer the full window.
        let usage = match (used, window) {
            (Some(used), Some(window)) => Some(Usage::rounded(used as f64 * 100.0 / window as f64)),
            _ => Usage::from_json(&context["used_percentage"]),
        };
        Self {
            used,
            window,
            usage,
        }
    }
}

/// The only file the chat view follows: the `transcript_path` of the report, when it is an
/// absolute `SESSION.jsonl` named after the report's own `session_id`. Any other path, such as
/// another file of the CLI's account folder, is refused.
fn session_transcript(input: &Value) -> Option<PathBuf> {
    let session = input["session_id"]
        .as_str()
        .filter(|id| !id.trim().is_empty())?;
    let path = Path::new(input["transcript_path"].as_str()?);
    let named = path.file_name()?.to_str()?.strip_suffix(".jsonl")? == session;
    (path.is_absolute() && named).then(|| path.to_owned())
}

fn text(value: &Value) -> Option<String> {
    let text = value.as_str()?;
    (!text.trim().is_empty()).then(|| text.to_owned())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Usage {
    pub percent: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    Green,
    Amber,
    Red,
}

impl Usage {
    fn from_json(value: &Value) -> Option<Self> {
        value.as_f64().map(Self::rounded)
    }

    fn rounded(used: f64) -> Self {
        Self {
            // Match printf "%.0f", including ties.
            percent: used.round_ties_even() as i64,
        }
    }

    pub fn level(self) -> Level {
        match self.percent {
            ..50 => Level::Green,
            50..75 => Level::Amber,
            _ => Level::Red,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_leaders_fields_and_rounds_percentages() {
        let status = LeaderStatus::parse(
            br#"{
                "model": {"display_name": "Opus"},
                "effort": {"level": "high"},
                "context_window": {"used_percentage": 48.5},
                "rate_limits": {"five_hour": {"used_percentage": 74.5}}
            }"#,
        )
        .unwrap();
        assert_eq!(status.model.as_deref(), Some("Opus"));
        assert_eq!(status.effort.as_deref(), Some("high"));
        assert_eq!(status.context.usage, Some(Usage { percent: 48 }));
        assert_eq!(status.five_hour, Some(Usage { percent: 74 }));
    }

    #[test]
    fn missing_fields_stay_missing_and_zero_is_a_reading() {
        let status = LeaderStatus::parse(
            br#"{
                "model": {"id": "opus"},
                "effort": {"level": ""},
                "context_window": {"used_percentage": 0},
                "rate_limits": {"five_hour": {"resets_at": 123}}
            }"#,
        )
        .unwrap();
        assert_eq!(status.model, None);
        assert_eq!(status.effort, None);
        assert_eq!(status.context.usage, Some(Usage { percent: 0 }));
        assert_eq!(status.five_hour, None);
        for input in ["", "{}", "{", "null", r#"{"model":{"display_name":123}}"#] {
            assert_eq!(LeaderStatus::parse(input.as_bytes()), None);
        }
    }

    #[test]
    fn the_context_is_the_share_of_the_models_whole_window() {
        let status = LeaderStatus::parse(
            br#"{"version": "2.1.358", "roomia_auto_compact_window": 300000,
                "context_window": {"total_input_tokens": 150000,
                    "context_window_size": 1000000, "used_percentage": 50}}"#,
        )
        .unwrap();
        assert_eq!(status.context_text().as_deref(), Some("15%"));
        assert_eq!(status.context.used, Some(150000));
        assert_eq!(status.context.window, Some(1000000));
    }

    #[test]
    fn context_keeps_partial_readings_without_inventing_counts() {
        let status = LeaderStatus::parse(
            br#"{"context_window":{"context_window_size":200000,"used_percentage":42}}"#,
        )
        .unwrap();
        assert_eq!(status.context.used, None);
        assert_eq!(status.context.window, Some(200000));
        assert_eq!(status.context_text().as_deref(), Some("42%"));

        let status = LeaderStatus::parse(
            br#"{"context_window":{"total_input_tokens":0,"context_window_size":0}}"#,
        )
        .unwrap();
        assert_eq!(status.context.used, Some(0));
        assert_eq!(status.context.window, None);
        assert_eq!(status.context_text(), None);
        assert_eq!(
            ContextReading::parse(&Value::Null),
            ContextReading::default()
        );
    }

    #[test]
    fn only_the_reporting_sessions_own_transcript_is_followed() {
        // A path without a drive is not absolute on Windows.
        let root = if cfg!(windows) { "C:" } else { "" };
        let transcript = |session: &str, path: &str| {
            session_transcript(&serde_json::json!({
                "session_id": session,
                "transcript_path": path,
            }))
        };
        let own = format!("{root}/home/u/.claude/projects/p/s-1.jsonl");
        assert_eq!(transcript("s-1", &own), Some(PathBuf::from(&own)));
        for (session, path) in [
            ("s-1", "/home/u/.claude/projects/p/s-2.jsonl"),
            ("s-1", "/home/u/.claude/.credentials.json"),
            ("s-1", "/home/u/.claude/history.jsonl"),
            ("s-1", "s-1.jsonl"),
            ("s-1", "/home/u/.claude/projects/p/s-1"),
            ("", "/home/u/.claude/projects/p/.jsonl"),
            ("s-1", ""),
        ] {
            let path = if path.starts_with('/') {
                format!("{root}{path}")
            } else {
                path.to_owned()
            };
            assert_eq!(transcript(session, &path), None, "{session} {path}");
        }
        let followed = format!("{root}/t/a.jsonl");
        let input = serde_json::json!({"session_id": "a", "transcript_path": followed});
        let status = LeaderStatus::parse(input.to_string().as_bytes()).unwrap();
        assert_eq!(status.transcript, Some(PathBuf::from(&followed)));
    }

    #[test]
    fn a_new_session_drops_the_previous_path_before_its_own_arrives() {
        let root = if cfg!(windows) { "C:" } else { "" };
        let old = PathBuf::from(format!("{root}/t/old.jsonl"));
        let same = LeaderStatus::parse(br#"{"session_id":"old"}"#).unwrap();
        assert_eq!(same.follow_path(Some(&old)), Some(old.as_path()));
        let switched = LeaderStatus::parse(br#"{"session_id":"new"}"#).unwrap();
        assert_eq!(switched.follow_path(Some(&old)), None);
        assert_eq!(switched.session_id(), None);
        let wrong = serde_json::json!({"session_id": "new", "transcript_path": old});
        let wrong = LeaderStatus::parse(wrong.to_string().as_bytes()).unwrap();
        assert_eq!(wrong.follow_path(Some(&old)), None);
        let new = PathBuf::from(format!("{root}/t/new.jsonl"));
        let report = serde_json::json!({"session_id": "new", "transcript_path": new});
        let ready = LeaderStatus::parse(report.to_string().as_bytes()).unwrap();
        assert_eq!(ready.follow_path(None), Some(new.as_path()));
        assert_eq!(ready.session_id(), Some("new"));
    }

    #[test]
    fn idle_mail_shows_after_a_quiet_delay_and_output_or_reading_resets_it() {
        let start = Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);
        let delay = Duration::from_secs(60);
        let mut idle = IdleMail::default();
        // Quiet time before the mail arrived does not count.
        assert!(!idle.observe(5, false, at(0), delay));
        assert!(!idle.observe(5, true, at(600), delay));
        assert!(!idle.observe(5, true, at(659), delay));
        assert!(idle.observe(5, true, at(660), delay));
        // Output means a turn is running: the delay starts again.
        assert!(!idle.observe(6, true, at(661), delay));
        assert!(!idle.observe(6, true, at(720), delay));
        assert!(idle.observe(6, true, at(721), delay));
        // Read mail clears it.
        assert!(!idle.observe(6, false, at(722), delay));
        assert!(!idle.observe(6, true, at(723), delay));
        // Zero turns the notice off.
        assert!(!idle.observe(6, true, at(9000), Duration::ZERO));
    }

    const RULE: &str = "────────────────────";

    /// A screen in the layout of Claude Code 2.1.358. A row starting with `~` is dim after `❯`.
    fn screen(rows: &[&str]) -> ClaudeScreen {
        ClaudeScreen {
            rows: rows
                .iter()
                .map(|row| match row.split_once('~') {
                    Some((solid, dim)) => ScreenRow {
                        text: format!("{solid}{dim}"),
                        solid: solid.trim_end().to_owned(),
                    },
                    None => ScreenRow {
                        text: (*row).to_owned(),
                        solid: (*row).to_owned(),
                    },
                })
                .collect(),
            title: "✳ Claude Code".to_owned(),
            bracketed_paste: true,
        }
    }

    fn idle(status_line: &str) -> ClaudeScreen {
        screen(&[
            "● Done.",
            RULE,
            "❯\u{a0}~Try \"refactor mod.rs\"",
            RULE,
            status_line,
        ])
    }

    /// The first decision on `screen`.
    fn first(screen: &ClaudeScreen, message: &str) -> Decision {
        Readiness::default().observe(screen, message, Instant::now())
    }

    #[test]
    fn a_message_is_submitted_only_after_an_empty_input_stood_still() {
        let start = Instant::now();
        let mut ready = Readiness::default();
        assert_eq!(idle("").input(), InputBox::Empty);
        assert_eq!(ready.observe(&idle("1s"), "hi", start), Decision::Wait);
        // The status line's own clock does not count as a turn.
        let almost = start + SETTLE - Duration::from_millis(1);
        assert_eq!(ready.observe(&idle("2s"), "hi", almost), Decision::Wait);
        assert_eq!(
            ready.observe(&idle("3s"), "hi", start + SETTLE),
            Decision::Submit
        );
    }

    #[test]
    fn a_conversation_that_keeps_changing_is_a_running_turn() {
        let start = Instant::now();
        let mut ready = Readiness::default();
        let mut at = Duration::ZERO;
        while at < SETTLE_LIMIT {
            let mut moving = idle("");
            moving.rows[0].text = format!("✻ Thinking… ({at:?})");
            assert_eq!(ready.observe(&moving, "hi", start + at), Decision::Wait);
            at += Duration::from_secs(1);
        }
        let mut moving = idle("");
        moving.rows[0].text = "✻ Thinking…".to_owned();
        assert_eq!(
            ready.observe(&moving, "hi", start + SETTLE_LIMIT),
            Decision::ByHand(Uncertain::Running)
        );
    }

    #[test]
    fn a_dialog_a_menu_or_an_unknown_screen_is_never_submitted_to() {
        let covered = Decision::ByHand(Uncertain::Covered);
        let trust = [
            RULE,
            " Trust every worktree listed in this folder, now or later?",
            " ❯ No, exit",
            "   Yes, trust every listed worktree",
            " enter to confirm · esc to cancel",
        ];
        assert_eq!(first(&screen(&trust), "1"), covered);
        // A choice that sits between rules, and a box without its closing rule.
        assert_eq!(first(&screen(&[RULE, "❯ 1. Yes", RULE]), "1"), covered);
        assert_eq!(first(&screen(&[RULE, "❯\u{a0}"]), "hi"), covered);
        assert_eq!(first(&screen(&[]), "hi"), covered);
        let mut raw = idle("");
        raw.bracketed_paste = false;
        assert_eq!(first(&raw, "one\ntwo"), covered);
    }

    #[test]
    fn typed_text_a_running_turn_and_a_command_are_left_to_the_person() {
        let typed = screen(&[RULE, "❯\u{a0}hello", "  second", RULE]);
        assert_eq!(typed.input(), InputBox::Typed("hellosecond".to_owned()));
        assert_eq!(first(&typed, "hi"), Decision::ByHand(Uncertain::Typed));

        let running = Decision::ByHand(Uncertain::Running);
        assert_eq!(first(&idle("  esc to interrupt"), "hi"), running);
        let mut titled = idle("");
        titled.title = "⠐ Fix the tests".to_owned();
        assert_eq!(first(&titled, "hi"), running);

        for message in ["/clear", " !ls", "# note"] {
            let command = Decision::ByHand(Uncertain::Command);
            assert_eq!(first(&idle(""), message), command, "{message}");
        }
    }

    #[test]
    fn enter_needs_just_the_message_in_the_input() {
        assert!(holds_message("hellosecond", "hello\n  second"));
        assert!(holds_message("[Pastedtext#1+9lines]", "a long message"));
        assert!(!holds_message("xhellosecond", "hello\nsecond"));
        assert!(!holds_message("[Pastedtext#1][Pastedtext#2]", "a"));
        assert!(!holds_message("", "a"));
    }

    #[test]
    fn only_a_prompt_recorded_after_the_start_confirms_a_message() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let prompt = |id: &str, text: &str| {
            let message = serde_json::json!({"role": "user", "content": text});
            let record = serde_json::json!({"type": "user", "uuid": id, "message": message});
            format!("{record}\n")
        };
        let mut log = prompt("1", "go on");
        fs::write(&path, &log).unwrap();
        let mut watch = TranscriptWatch::new(path.clone());
        assert!(!watch.gained("go on", false));

        log += &prompt("2", "wait, go on");
        fs::write(&path, &log).unwrap();
        assert!(!watch.gained("go on", false));

        log += &prompt("3", "go on");
        fs::write(&path, &log).unwrap();
        assert!(watch.gained("go on", false));

        log += &prompt("4", "first\ngo on");
        fs::write(&path, &log).unwrap();
        assert!(watch.gained("go on", true));
    }

    #[test]
    fn colours_follow_the_displayed_percentage() {
        for (json, expected, level) in [
            ("49.4", 49, Level::Green),
            ("49.5", 50, Level::Amber),
            ("74.4", 74, Level::Amber),
            ("74.6", 75, Level::Red),
            ("100", 100, Level::Red),
        ] {
            let value = serde_json::from_str(json).unwrap();
            let usage = Usage::from_json(&value).unwrap();
            assert_eq!(usage.percent, expected);
            assert_eq!(usage.level(), level);
        }
    }
}
