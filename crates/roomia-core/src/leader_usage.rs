//! Token totals of the Claude leader's own interactive sessions, numbers only.
//!
//! Each Claude Code status line hook can read the session transcript JSONL and record the summed
//! assistant token counts (one line per session, rewritten at most once a minute) in
//! `$XDG_CACHE_HOME/roomia/leader-usage.jsonl`. Prompt text, transcript file paths and credentials
//! are never stored.
//!
//! The room total is apart from the hook: [`catch_up`] reads the Claude Code and Codex logs of the
//! sessions that ended in the room's workspace and keeps one [`EndedSession`] per session id.

use chrono::{DateTime, NaiveTime, TimeDelta, Utc};
use roomia_platform::fs::FileLock as _;
use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    fs::{self, File, OpenOptions},
    io::{self, BufRead, BufReader, Write},
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    accounts,
    adapter::{Usage, tokens},
    leaders,
    room::Room,
};

/// Minimum interval between rewrites of one session's line.
pub const THROTTLE_SECONDS: i64 = 60;
const KEEP: usize = 500;

/// Summed token counts for one leader session.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenTotals {
    pub input_tokens: u64,
    pub cache_read_input_tokens: u64,
    pub cache_creation_input_tokens: u64,
    pub output_tokens: u64,
}

impl TokenTotals {
    pub fn is_zero(&self) -> bool {
        self.input_tokens == 0
            && self.cache_read_input_tokens == 0
            && self.cache_creation_input_tokens == 0
            && self.output_tokens == 0
    }

    fn saturating_add(self, other: Self) -> Self {
        Self {
            input_tokens: self.input_tokens.saturating_add(other.input_tokens),
            cache_read_input_tokens: self
                .cache_read_input_tokens
                .saturating_add(other.cache_read_input_tokens),
            cache_creation_input_tokens: self
                .cache_creation_input_tokens
                .saturating_add(other.cache_creation_input_tokens),
            output_tokens: self.output_tokens.saturating_add(other.output_tokens),
        }
    }

    /// As a job counts them: the input holds the cache reads and writes too.
    fn as_job_usage(self) -> Usage {
        Usage {
            input_tokens: self
                .input_tokens
                .saturating_add(self.cache_creation_input_tokens)
                .saturating_add(self.cache_read_input_tokens),
            cached_tokens: self.cache_read_input_tokens,
            output_tokens: self.output_tokens,
        }
    }

    /// `12k in · 340k cached · 8k out`. "In" is what was not read from the cache, so it
    /// includes cache writes.
    pub fn summary(&self) -> String {
        use crate::cost_summary::tokens;
        roomia_i18n::t(
            "center.leader_tokens",
            "{input} in · {cached} cached · {output} out",
        )
        .replace(
            "{input}",
            &tokens(
                self.input_tokens
                    .saturating_add(self.cache_creation_input_tokens),
            ),
        )
        .replace("{cached}", &tokens(self.cache_read_input_tokens))
        .replace("{output}", &tokens(self.output_tokens))
    }
}

/// One session's latest recorded token totals in `leader-usage.jsonl`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub session_id: String,
    pub adapter: String,
    pub account_key: String,
    /// [`room_key`] of the room the session was last seen in. Absent outside a room and in
    /// entries written before rooms were recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub room_key: Option<String>,
    #[serde(flatten)]
    pub tokens: TokenTotals,
    pub updated_at: i64,
}

/// Sum the four token fields over assistant messages in a Claude Code transcript JSONL.
///
/// Each `message.id` is counted once, since Claude Code writes one JSONL line per content block
/// of an assistant message. Malformed lines, non-assistant entries, `<synthetic>` messages and
/// missing fields are ignored.
pub fn sum_transcript(jsonl: &str) -> TokenTotals {
    let mut seen = HashSet::new();
    let mut totals = TokenTotals::default();
    for line in jsonl.lines() {
        observe_line(&mut seen, &mut totals, line);
    }
    totals
}

/// Stream-sum a transcript JSONL file on disk without loading it all into memory.
pub fn sum_transcript_file(path: &Path) -> io::Result<TokenTotals> {
    let mut reader = BufReader::new(File::open(path)?);
    let mut seen = HashSet::new();
    let mut totals = TokenTotals::default();
    let mut line = String::new();
    loop {
        line.clear();
        if reader.read_line(&mut line)? == 0 {
            break;
        }
        observe_line(&mut seen, &mut totals, &line);
    }
    Ok(totals)
}

fn observe_line(seen: &mut HashSet<String>, totals: &mut TokenTotals, line: &str) {
    if !line.contains("\"assistant\"") {
        return;
    }
    let Ok(event) = serde_json::from_str::<Value>(line) else {
        return;
    };
    if event["type"] != "assistant" {
        return;
    }
    let message = &event["message"];
    if message["model"] == "<synthetic>" {
        return;
    }
    let usage = &message["usage"];
    if !usage.is_object() {
        return;
    }
    let is_new = message["id"]
        .as_str()
        .filter(|id| !id.is_empty())
        .is_none_or(|id| seen.insert(id.to_owned()));
    if !is_new {
        return;
    }
    totals.input_tokens = totals
        .input_tokens
        .saturating_add(tokens(usage, "input_tokens"));
    totals.cache_read_input_tokens = totals
        .cache_read_input_tokens
        .saturating_add(tokens(usage, "cache_read_input_tokens"));
    totals.cache_creation_input_tokens = totals
        .cache_creation_input_tokens
        .saturating_add(tokens(usage, "cache_creation_input_tokens"));
    totals.output_tokens = totals
        .output_tokens
        .saturating_add(tokens(usage, "output_tokens"));
}

/// Stable, path-free account key matching `burn::path` (`"default"` or canonical path digest).
pub fn account_key(dir: Option<&Path>) -> String {
    dir.map_or_else(
        || "default".to_owned(),
        |dir| {
            crate::state::path_digest(
                &roomia_platform::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_owned()),
            )
        },
    )
}

pub fn path(home: &Path) -> PathBuf {
    crate::quota::cache_dir(home).join("leader-usage.jsonl")
}

/// Stable, path-free key for a room folder.
pub fn room_key(room: &Path) -> String {
    account_key(Some(room))
}

/// Observed percentage points of the current windows since the session's first reading.
/// The provider reports account usage, so other work between readings can affect the delta.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize)]
pub struct SessionShare {
    pub five_hour: Option<f32>,
    pub weekly: Option<f32>,
}

impl SessionShare {
    /// Only the windows with an observed rise; `None` when there is none.
    pub fn summary(self) -> Option<String> {
        use roomia_i18n::t;
        let part = |text: &str, value: f32| text.replace("{share}", &format!("{value:.1}%"));
        let parts: Vec<_> = [
            self.five_hour
                .map(|value| part(t("leader_usage.five_hour", "5 h {share}"), value)),
            self.weekly
                .map(|value| part(t("leader_usage.weekly", "weekly {share}"), value)),
        ]
        .into_iter()
        .flatten()
        .collect();
        (!parts.is_empty()).then(|| parts.join(" · "))
    }
}

fn session_share(
    samples: &[crate::burn::Sample],
    session_id: &str,
    now: DateTime<Utc>,
) -> SessionShare {
    let session = crate::state::digest(session_id.as_bytes());
    let points = |window: &str| {
        let mut readings = samples
            .iter()
            .filter(|sample| sample.window == window)
            .rev();
        let last = readings.next()?;
        let reset = last.resets_at?;
        if reset <= now || last.at > now || session_id.is_empty() {
            return None;
        }
        let mut first = last;
        loop {
            let leader = first.leader.as_ref()?;
            if leader.session != session || !(0.0..=100.0).contains(&first.used) {
                return None;
            }
            if !leader.activity {
                break;
            }
            // A trimmed history cannot establish where this session began.
            let previous = readings.next()?;
            if previous.resets_at? != reset {
                break;
            }
            if previous.at >= first.at || previous.used > first.used {
                return None;
            }
            first = previous;
        }
        (first.at < last.at).then_some(last.used - first.used)
    };
    SessionShare {
        five_hour: points("5 h"),
        weekly: points("Weekly"),
    }
}

/// The leader tokens of one room. Each total covers whole sessions: `today` (since 00:00 UTC) and
/// `week` count every token of the sessions last recorded in that window. Sessions recorded after
/// `now` are left out.
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct RoomUsage {
    /// The most recently recorded session.
    pub session: TokenTotals,
    pub session_share: SessionShare,
    pub session_updated_at: i64,
    pub today: TokenTotals,
    pub week: TokenTotals,
}

impl RoomUsage {
    pub fn session_summary(self) -> String {
        use roomia_i18n::t;
        let mut text = t("leader_usage.session", "Leader session {tokens}")
            .replace("{tokens}", &self.session.summary());
        if let Some(windows) = self.session_share.summary() {
            text.push_str(" · ");
            text.push_str(
                &t("leader_usage.observed", "observed quota use {windows}")
                    .replace("{windows}", &windows),
            );
        }
        text
    }
}

/// `None` when no session was recorded for the room up to `now`.
pub fn room_usage(entries: &[Entry], room_key: &str, now: DateTime<Utc>) -> Option<RoomUsage> {
    let room = entries
        .iter()
        .filter(|entry| entry.room_key.as_deref() == Some(room_key));
    totals(room, now).map(|(usage, _)| usage)
}

fn totals<'a>(
    room: impl Iterator<Item = &'a Entry> + Clone,
    now: DateTime<Utc>,
) -> Option<(RoomUsage, &'a Entry)> {
    let room = room.filter(|entry| entry.updated_at <= now.timestamp());
    let latest = room.clone().max_by_key(|entry| entry.updated_at)?;
    let today = now.date_naive().and_time(NaiveTime::MIN).and_utc();
    let since = |start: DateTime<Utc>| {
        room.clone()
            .filter(|entry| entry.updated_at >= start.timestamp())
            .fold(TokenTotals::default(), |sum, entry| {
                sum.saturating_add(entry.tokens)
            })
    };
    let usage = RoomUsage {
        session: latest.tokens,
        session_share: SessionShare::default(),
        session_updated_at: latest.updated_at,
        today: since(today),
        week: since(now - TimeDelta::days(7)),
    };
    Some((usage, latest))
}

/// The room's totals, narrowed to one Claude account when `account` is given.
fn account_totals<'a>(
    entries: &'a [Entry],
    room_key: &str,
    account: Option<&str>,
    now: DateTime<Utc>,
) -> Option<(RoomUsage, &'a Entry)> {
    let matching = entries.iter().filter(|entry| {
        entry.room_key.as_deref() == Some(room_key)
            && account.is_none_or(|id| entry.adapter == "claude" && entry.account_key == id)
    });
    totals(matching, now)
}

/// Match the latest room session to its own account's history. An estimate already
/// has the selected account's readings, so it can pass them along with its key.
pub fn for_room(
    home: &Path,
    room: &Path,
    now: DateTime<Utc>,
    account: Option<(&str, &[crate::burn::Sample])>,
) -> Option<RoomUsage> {
    let file = path(home);
    if !file.is_absolute() {
        return None;
    }
    let entries = load(&file);
    let key = room_key(room);
    let (mut usage, latest) = account_totals(&entries, &key, account.map(|(id, _)| id), now)?;
    let id = &latest.account_key;
    if let Some((_, samples)) = account {
        usage.session_share = session_share(samples, &latest.session_id, now);
    } else if latest.adapter == "claude"
        && (id == "default" || (id.len() == 64 && id.bytes().all(|byte| byte.is_ascii_hexdigit())))
    {
        let history = crate::burn::path_for_key(home, "claude", id);
        usage.session_share = session_share(&crate::burn::load(&history), &latest.session_id, now);
    }
    Some(usage)
}

pub fn load(path: &Path) -> Vec<Entry> {
    crate::state::read_json_lines(path)
}

fn is_throttled(existing: &Entry, now_unix: i64) -> bool {
    now_unix >= existing.updated_at && now_unix - existing.updated_at < THROTTLE_SECONDS
}

/// Record one session's token totals in `leader-usage.jsonl` under a lock on the cache folder.
///
/// New sessions append one line (trimming to [`KEEP`] when full). Existing sessions rewrite their
/// line in place at most once every [`THROTTLE_SECONDS`], returning `Ok(false)` when throttled.
pub fn record(path: &Path, entry: &Entry) -> anyhow::Result<bool> {
    if entry.session_id.is_empty() {
        return Ok(false);
    }
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;
    let lock = roomia_platform::fs::open_dir_lock(parent)?;
    lock.lock_file()?;
    let _guard = crate::state::UnlockOnDrop(lock);
    let mut entries = load(path);
    if let Some(pos) = entries
        .iter()
        .position(|existing| existing.session_id == entry.session_id)
    {
        if is_throttled(&entries[pos], entry.updated_at) {
            return Ok(false);
        }
        let room_key = entry
            .room_key
            .clone()
            .or_else(|| entries[pos].room_key.take());
        entries[pos] = Entry {
            room_key,
            ..entry.clone()
        };
        let mut kept_one = false;
        entries.retain(|existing| {
            if existing.session_id != entry.session_id {
                true
            } else if !kept_one {
                kept_one = true;
                true
            } else {
                false
            }
        });
        if entries.len() > KEEP {
            let skip = entries.len() - KEEP;
            entries.drain(..skip);
        }
        let text: String = entries
            .iter()
            .filter_map(|item| serde_json::to_string(item).ok().map(|line| line + "\n"))
            .collect();
        crate::room::atomic_write(path, text.as_bytes())?;
        return Ok(true);
    }
    if entries.len() + 1 > KEEP {
        entries.push(entry.clone());
        let skip = entries.len() - KEEP;
        let text: String = entries
            .iter()
            .skip(skip)
            .filter_map(|item| serde_json::to_string(item).ok().map(|line| line + "\n"))
            .collect();
        crate::room::atomic_write(path, text.as_bytes())?;
        return Ok(true);
    }
    let line = serde_json::to_string(entry)? + "\n";
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?
        .write_all(line.as_bytes())?;
    Ok(true)
}

/// Sum `transcript` and record it for `session_id`, skipping the transcript read when the session
/// was already recorded within [`THROTTLE_SECONDS`] or has no assistant tokens yet.
pub fn record_transcript(
    path: &Path,
    transcript: &Path,
    session_id: &str,
    adapter: &str,
    account_key: &str,
    room_key: Option<&str>,
    now_unix: i64,
) -> anyhow::Result<bool> {
    if session_id.is_empty() {
        return Ok(false);
    }
    if load(path)
        .iter()
        .any(|existing| existing.session_id == session_id && is_throttled(existing, now_unix))
    {
        return Ok(false);
    }
    let tokens = sum_transcript_file(transcript)?;
    if tokens.is_zero() {
        return Ok(false);
    }
    record(
        path,
        &Entry {
            session_id: session_id.to_owned(),
            adapter: adapter.to_owned(),
            account_key: account_key.to_owned(),
            room_key: room_key.map(str::to_owned),
            tokens,
            updated_at: now_unix,
        },
    )
}

/// One ended leader session as its log last showed it: a line of the room's sessions file.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EndedSession {
    pub session_id: String,
    pub adapter: String,
    /// The same kinds as a job's: `input_tokens` holds every prompt token, cache reads and cache
    /// writes included.
    #[serde(flatten)]
    pub usage: Usage,
    /// The time of the log's last entry.
    pub ended_at: DateTime<Utc>,
    /// The log's size when read. Only a longer log is read again.
    pub log_bytes: u64,
}

/// The config folders whose session logs are read.
#[derive(Clone, Debug, Default)]
pub struct LogDirs {
    pub claude: BTreeSet<PathBuf>,
    pub codex: BTreeSet<PathBuf>,
}

impl LogDirs {
    /// The primary logins' folders and every registered account's.
    pub fn registered() -> Self {
        let mut dirs = Self::default();
        for (service, found) in [("claude", &mut dirs.claude), ("codex", &mut dirs.codex)] {
            found.extend(
                [
                    crate::quota::primary_dir(service),
                    crate::quota::default_dir(service),
                ]
                .into_iter()
                .flatten()
                .map(|dir| accounts::canonical(&dir)),
            );
        }
        for account in accounts::all() {
            let found = match account.service.as_str() {
                "claude" => &mut dirs.claude,
                "codex" => &mut dirs.codex,
                _ => continue,
            };
            found.extend(account.session_dirs());
        }
        dirs
    }
}

/// The folder of the rooms' sessions files. It is state, not cache: a record outlives its log.
pub fn sessions_dir() -> anyhow::Result<PathBuf> {
    Ok(crate::state::base_path()?.join("leader-sessions"))
}

/// The room's file in `dir`, named by its identity so it follows a moved room.
pub fn sessions_file(dir: &Path, room: &Room) -> PathBuf {
    let key = room
        .id()
        .ok()
        .flatten()
        .map_or_else(|| room_key(room.path()), |id| id.to_string());
    dir.join(format!("{key}.jsonl"))
}

/// The provider session ids of the room's jobs and calls.
fn job_sessions(room: &Room) -> BTreeSet<String> {
    let mut ids = crate::jobs::session_ids(room.path());
    ids.extend(
        room.cost_history()
            .unwrap_or_default()
            .into_iter()
            .map(|entry| entry.session),
    );
    ids
}

/// The room's counted sessions in `file`. A job's session is left out even when it was stored
/// before a job record named it.
pub fn ended_sessions(file: &Path, room: &Room) -> Vec<EndedSession> {
    let mut sessions: Vec<EndedSession> = crate::state::read_json_lines(file);
    if !sessions.is_empty() {
        let jobs = job_sessions(room);
        sessions.retain(|session| !jobs.contains(&session.session_id));
    }
    sessions
}

/// Count the sessions that ended in the room's workspace since the last time, those of crashed
/// leaders and of CLIs started without `roomia lead` included.
pub fn catch_up(room: &Room) -> anyhow::Result<()> {
    let running = running_leaders()?;
    let file = sessions_file(&sessions_dir()?, room);
    catch_up_from(&file, room, &LogDirs::registered(), &running)
}

/// The leaders whose sessions have not ended.
pub fn running_leaders() -> anyhow::Result<Vec<leaders::Record>> {
    Ok(leaders::running_in(&leaders::directory()?)
        .into_values()
        .flatten()
        .map(|found| found.record)
        .collect())
}

/// [`catch_up`] over the logs in `dirs`, into `file`, leaving out what the `running` leaders
/// may still be writing.
pub fn catch_up_from(
    file: &Path,
    room: &Room,
    dirs: &LogDirs,
    running: &[leaders::Record],
) -> anyhow::Result<()> {
    let workspace = accounts::canonical(&room.workspace());
    let logs = session_logs(dirs, &BTreeSet::from([workspace.clone()]));
    count_logs(file, room, &workspace, &logs, running)
}

/// [`catch_up_from`] for several rooms, listing the logs once, into their files in `dir`.
/// Returns the positions in `rooms` of those whose sessions could not be kept.
pub fn catch_up_all(
    dir: &Path,
    rooms: &[Room],
    dirs: &LogDirs,
    running: &[leaders::Record],
) -> Vec<usize> {
    let workspaces: Vec<_> = rooms
        .iter()
        .map(|room| accounts::canonical(&room.workspace()))
        .collect();
    let logs = session_logs(dirs, &workspaces.iter().cloned().collect());
    rooms
        .iter()
        .zip(&workspaces)
        .enumerate()
        .filter_map(|(ix, (room, workspace))| {
            let file = sessions_file(dir, room);
            count_logs(&file, room, workspace, &logs, running)
                .is_err()
                .then_some(ix)
        })
        .collect()
}

/// Keeps in `file` the new or longer ones of `logs`, each with the folder it started in, that
/// are sessions of `room`.
fn count_logs(
    file: &Path,
    room: &Room,
    workspace: &Path,
    logs: &[(PathBuf, SessionLog)],
    running: &[leaders::Record],
) -> anyhow::Result<()> {
    let stored: BTreeMap<String, u64> = crate::state::read_json_lines::<EndedSession>(file)
        .into_iter()
        .map(|session| (session.session_id, session.log_bytes))
        .collect();
    let jobs = job_sessions(room);
    let found: Vec<_> = logs
        .iter()
        .filter(|(cwd, _)| cwd == workspace)
        .map(|(_, log)| log)
        .filter(|log| !jobs.contains(&log.session_id))
        .filter(|log| {
            stored
                .get(&log.session_id)
                .is_none_or(|&bytes| bytes < log.bytes)
        })
        .filter(|log| !running.iter().any(|leader| holds(leader, log, workspace)))
        .filter_map(SessionLog::read)
        .collect();
    if found.is_empty() {
        return Ok(());
    }
    keep(file, found)
}

/// Put each session in `file`, in place of the record with its id unless that one was read from
/// a longer log.
fn keep(file: &Path, found: Vec<EndedSession>) -> anyhow::Result<()> {
    let parent = crate::state::parent_or_dot(file);
    fs::create_dir_all(parent)?;
    let lock = roomia_platform::fs::open_dir_lock(parent)?;
    lock.lock_file()?;
    let _guard = crate::state::UnlockOnDrop(lock);
    let mut sessions: BTreeMap<String, EndedSession> =
        crate::state::read_json_lines::<EndedSession>(file)
            .into_iter()
            .map(|session| (session.session_id.clone(), session))
            .collect();
    for session in found {
        if sessions
            .get(&session.session_id)
            .is_none_or(|old| old.log_bytes <= session.log_bytes)
        {
            sessions.insert(session.session_id.clone(), session);
        }
    }
    let mut text = String::new();
    for session in sessions.values() {
        text.push_str(&serde_json::to_string(session)?);
        text.push('\n');
    }
    crate::room::atomic_write(file, text.as_bytes())?;
    Ok(())
}

/// One session's log on disk.
struct SessionLog {
    adapter: &'static str,
    session_id: String,
    /// The session's own file, then those of its subagents.
    files: Vec<PathBuf>,
    bytes: u64,
    modified: DateTime<Utc>,
}

impl SessionLog {
    fn new(adapter: &'static str, session_id: String, files: Vec<PathBuf>) -> Option<Self> {
        let mut bytes = 0_u64;
        let mut modified = None;
        for meta in files.iter().filter_map(|file| fs::metadata(file).ok()) {
            bytes = bytes.saturating_add(meta.len());
            modified = modified.max(meta.modified().ok());
        }
        Some(Self {
            adapter,
            session_id,
            files,
            bytes,
            modified: modified?.into(),
        })
    }

    /// `None` for a log without tokens.
    fn read(&self) -> Option<EndedSession> {
        let mut ended_at = None;
        let mut seen = HashSet::new();
        let mut claude = TokenTotals::default();
        let mut usage = Usage::default();
        for file in &self.files {
            if self.adapter == "codex" {
                usage.add(crate::adapters::codex::rollout_usage(file));
            }
            let Ok(file) = File::open(file) else {
                continue;
            };
            for line in BufReader::new(file).split(b'\n').map_while(Result::ok) {
                let line = String::from_utf8_lossy(&line);
                ended_at = ended_at.max(line_time(&line));
                if self.adapter == "claude" {
                    observe_line(&mut seen, &mut claude, &line);
                }
            }
        }
        if self.adapter == "claude" {
            usage = claude.as_job_usage();
        }
        (usage != Usage::default()).then(|| EndedSession {
            session_id: self.session_id.clone(),
            adapter: self.adapter.to_owned(),
            usage,
            ended_at: ended_at.unwrap_or(self.modified),
            log_bytes: self.bytes,
        })
    }
}

fn line_time(line: &str) -> Option<DateTime<Utc>> {
    #[derive(Deserialize)]
    struct Stamped {
        timestamp: DateTime<Utc>,
    }
    serde_json::from_str::<Stamped>(line)
        .ok()
        .map(|line| line.timestamp)
}

/// Whether a running leader may still be writing `log`. Without its session id, any log of its
/// program written since it started in this workspace may be its own.
fn holds(leader: &leaders::Record, log: &SessionLog, workspace: &Path) -> bool {
    match &leader.session {
        Some(id) => *id == log.session_id,
        None => {
            leader.program == log.adapter
                && log.modified >= leader.started
                && accounts::canonical(&leader.workspace) == workspace
        }
    }
}

fn children(dir: &Path) -> impl Iterator<Item = PathBuf> + use<> {
    fs::read_dir(dir)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .map(|entry| entry.path())
}

/// The logs of the sessions a person ran in one of `workspaces`, each with that folder.
fn session_logs(dirs: &LogDirs, workspaces: &BTreeSet<PathBuf>) -> Vec<(PathBuf, SessionLog)> {
    let mut logs: Vec<_> = dirs
        .claude
        .iter()
        .flat_map(|dir| children(&dir.join("projects")))
        .flat_map(|project| children(&project))
        .filter_map(|path| claude_log(&path, workspaces))
        .collect();
    for dir in &dirs.codex {
        let mut files = Vec::new();
        crate::quota::rollouts(&dir.join("sessions"), &mut files);
        logs.extend(
            files
                .into_iter()
                .filter_map(|(_, path)| codex_log(path, workspaces)),
        );
    }
    logs
}

/// `projects/PROJECT/SESSION.jsonl`, with the logs in `SESSION/subagents/`.
fn claude_log(path: &Path, workspaces: &BTreeSet<PathBuf>) -> Option<(PathBuf, SessionLog)> {
    if path.extension()? != "jsonl" {
        return None;
    }
    let id = path.file_stem()?.to_str()?;
    // A subagent's log beside the sessions is not a session.
    if id.starts_with("agent-") {
        return None;
    }
    let cwd = claude_started_in(path).filter(|cwd| workspaces.contains(cwd))?;
    let mut files = vec![path.to_owned()];
    files.extend(
        children(&path.with_extension("").join("subagents"))
            .filter(|file| file.extension().is_some_and(|ext| ext == "jsonl")),
    );
    Some((cwd, SessionLog::new("claude", id.to_owned(), files)?))
}

/// The folder the session started in; `None` for one started through the SDK (`claude -p`).
fn claude_started_in(path: &Path) -> Option<PathBuf> {
    let file = File::open(path).ok()?;
    for line in BufReader::new(file).split(b'\n').map_while(Result::ok) {
        let Ok(event) = serde_json::from_slice::<Value>(&line) else {
            continue;
        };
        let Some(cwd) = event["cwd"].as_str() else {
            continue;
        };
        let sdk = event["entrypoint"]
            .as_str()
            .is_some_and(|entrypoint| entrypoint.starts_with("sdk"));
        return (!sdk).then(|| accounts::canonical(Path::new(cwd)));
    }
    None
}

/// An interactive rollout whose `session_meta`, its first line, names one of `workspaces`.
fn codex_log(path: PathBuf, workspaces: &BTreeSet<PathBuf>) -> Option<(PathBuf, SessionLog)> {
    let mut line = String::new();
    BufReader::new(File::open(&path).ok()?)
        .read_line(&mut line)
        .ok()?;
    let meta: Value = serde_json::from_str(line.trim()).ok()?;
    let payload = &meta["payload"];
    if meta["type"] != "session_meta" || !crate::wake_codex::is_interactive(payload) {
        return None;
    }
    let cwd = accounts::canonical(Path::new(payload["cwd"].as_str()?));
    if !workspaces.contains(&cwd) {
        return None;
    }
    let log = SessionLog::new("codex", payload["id"].as_str()?.to_owned(), vec![path])?;
    Some((cwd, log))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A room folder with a job that ran in session `job-session`.
    fn room_with_job(dir: &Path) -> anyhow::Result<Room> {
        let path = dir.join("room");
        fs::create_dir_all(path.join("jobs"))?;
        fs::write(path.join("sessions.json"), "{}")?;
        fs::write(
            path.join("jobs").join("j1.json"),
            r#"{"session":"job-session"}"#,
        )?;
        Room::open(&path)
    }

    fn append(path: &Path, lines: &[Value]) -> anyhow::Result<()> {
        fs::create_dir_all(crate::state::parent_or_dot(path))?;
        let mut file = OpenOptions::new().create(true).append(true).open(path)?;
        for line in lines {
            writeln!(file, "{line}")?;
        }
        Ok(())
    }

    fn claude_line(cwd: &Path, id: &str, time: &str) -> Value {
        json!({
            "type": "assistant",
            "cwd": cwd,
            "entrypoint": "cli",
            "timestamp": time,
            "message": {
                "id": id,
                "usage": {
                    "input_tokens": 1,
                    "cache_read_input_tokens": 20,
                    "cache_creation_input_tokens": 300,
                    "output_tokens": 4000
                }
            }
        })
    }

    fn rollout(cwd: &Path, id: &str, source: &str) -> [Value; 2] {
        let count = json!({"input_tokens": 50, "cached_input_tokens": 30, "output_tokens": 7});
        [
            json!({
                "type": "session_meta",
                "timestamp": "2026-12-09T08:00:00Z",
                "payload": {"id": id, "cwd": cwd, "source": source}
            }),
            json!({
                "type": "event_msg",
                "timestamp": "2026-12-09T09:00:00Z",
                "payload": {
                    "type": "token_count",
                    "info": {"total_token_usage": count, "last_token_usage": count}
                }
            }),
        ]
    }

    fn counted(file: &Path, room: &Room) -> Vec<(String, u64, u64)> {
        ended_sessions(file, room)
            .into_iter()
            .map(|session| {
                (
                    session.session_id,
                    session.usage.input_tokens,
                    session.usage.output_tokens,
                )
            })
            .collect()
    }

    #[test]
    fn catch_up_keeps_one_record_per_ended_session_of_the_workspace() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let room = room_with_job(dir.path())?;
        let workspace = room.workspace();
        let dirs = LogDirs {
            claude: [dir.path().join("claude")].into(),
            codex: [dir.path().join("codex")].into(),
        };
        let project = dir.path().join("claude/projects/p");
        let first = claude_line(&workspace, "m1", "2026-12-09T10:00:00Z");
        let log = project.join("lead.jsonl");
        // The second content block of m1 repeats its usage.
        append(&log, &[first.clone(), first])?;
        append(
            &project.join("lead/subagents/agent-1.jsonl"),
            &[claude_line(&workspace, "sub", "2026-12-09T10:00:00Z")],
        )?;
        append(
            &project.join("job-session.jsonl"),
            &[claude_line(&workspace, "j", "2026-12-09T10:00:00Z")],
        )?;
        append(
            &project.join("elsewhere.jsonl"),
            &[claude_line(dir.path(), "e", "2026-12-09T10:00:00Z")],
        )?;
        let mut sdk = claude_line(&workspace, "s", "2026-12-09T10:00:00Z");
        sdk["entrypoint"] = json!("sdk-cli");
        append(&project.join("headless.jsonl"), &[sdk])?;
        let sessions = dir.path().join("codex/sessions/2026/12/09");
        append(
            &sessions.join("rollout-a.jsonl"),
            &rollout(&workspace, "thread", "cli"),
        )?;
        append(
            &sessions.join("rollout-b.jsonl"),
            &rollout(&workspace, "exec-thread", "exec"),
        )?;
        let file = dir.path().join("state/room.jsonl");

        catch_up_from(&file, &room, &dirs, &[])?;
        catch_up_from(&file, &room, &dirs, &[])?;
        assert_eq!(
            counted(&file, &room),
            [("lead".into(), 642, 8000), ("thread".into(), 50, 7)]
        );

        // Resumed: the same log, longer, replaces the record.
        append(
            &log,
            &[claude_line(&workspace, "m2", "2026-12-10T10:00:00Z")],
        )?;
        catch_up_from(&file, &room, &dirs, &[])?;
        assert_eq!(
            counted(&file, &room),
            [("lead".into(), 963, 12000), ("thread".into(), 50, 7)]
        );
        assert_eq!(
            ended_sessions(&file, &room)[0].ended_at,
            "2026-12-10T10:00:00Z".parse::<DateTime<Utc>>()?
        );

        // The record outlives the log.
        fs::remove_file(&log)?;
        catch_up_from(&file, &room, &dirs, &[])?;
        assert_eq!(counted(&file, &room).len(), 2);

        // A session a job record names only later is no longer counted.
        fs::write(
            room.path().join("jobs").join("j2.json"),
            r#"{"session":"thread"}"#,
        )?;
        assert_eq!(counted(&file, &room), [("lead".into(), 963, 12000)]);
        Ok(())
    }

    #[test]
    fn a_running_leaders_session_is_counted_only_after_it_ends() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let room = room_with_job(dir.path())?;
        let workspace = room.workspace();
        let dirs = LogDirs {
            claude: [dir.path().join("claude")].into(),
            codex: [dir.path().join("codex")].into(),
        };
        append(
            &dir.path().join("claude/projects/p/lead.jsonl"),
            &[claude_line(&workspace, "m1", "2026-12-09T10:00:00Z")],
        )?;
        append(
            &dir.path().join("codex/sessions/rollout-a.jsonl"),
            &rollout(&workspace, "thread", "cli"),
        )?;
        let leader = |program: &str, session: Option<&str>| leaders::Record {
            room: room.path().to_owned(),
            account: program.into(),
            program: program.into(),
            pid: 1,
            birth: None,
            wrapper: 1,
            run: "run".into(),
            session: session.map(str::to_owned),
            transcript: None,
            workspace: workspace.clone(),
            started: Utc::now() - TimeDelta::hours(1),
            resumed: None,
            fork: false,
            picked: false,
            room_id: None,
        };
        let file = dir.path().join("state/room.jsonl");
        let running = [leader("claude", Some("lead")), leader("codex", None)];
        catch_up_from(&file, &room, &dirs, &running)?;
        assert!(counted(&file, &room).is_empty());
        catch_up_from(&file, &room, &dirs, &[])?;
        assert_eq!(counted(&file, &room).len(), 2);
        Ok(())
    }

    #[test]
    fn sums_assistant_tokens_counting_duplicate_message_ids_once() {
        let lines = [
            json!({
                "type": "user",
                "message": {"role": "user", "content": "secret prompt text"}
            }),
            json!({
                "type": "assistant",
                "message": {
                    "id": "msg_1",
                    "model": "claude-opus-4-7",
                    "usage": {
                        "input_tokens": 100,
                        "cache_read_input_tokens": 2_000,
                        "cache_creation_input_tokens": 500,
                        "output_tokens": 40
                    }
                }
            }),
            // Second content block for msg_1 must not be double-counted.
            json!({
                "type": "assistant",
                "message": {
                    "id": "msg_1",
                    "model": "claude-opus-4-7",
                    "usage": {
                        "input_tokens": 100,
                        "cache_read_input_tokens": 2_000,
                        "cache_creation_input_tokens": 500,
                        "output_tokens": 40
                    }
                }
            }),
            json!({
                "type": "assistant",
                "message": {
                    "id": "msg_2",
                    "model": "claude-opus-4-7",
                    "usage": {
                        "input_tokens": 25,
                        "cache_read_input_tokens": 3_000,
                        "cache_creation_input_tokens": 0,
                        "output_tokens": 60
                    }
                }
            }),
            // Synthetic assistant message is ignored.
            json!({
                "type": "assistant",
                "message": {
                    "id": "msg_syn",
                    "model": "<synthetic>",
                    "usage": {
                        "input_tokens": 999,
                        "output_tokens": 999
                    }
                }
            }),
        ];
        let jsonl = lines
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(
            sum_transcript(&jsonl),
            TokenTotals {
                input_tokens: 125,
                cache_read_input_tokens: 5_000,
                cache_creation_input_tokens: 500,
                output_tokens: 100,
            }
        );
    }

    #[test]
    fn handles_missing_fields_and_malformed_lines() {
        let jsonl = [
            "",
            "{not json at all",
            r#"{"type":"assistant","message":{"id":"msg_no_usage","content":[]}}"#,
            // Later block for msg_no_usage carries usage and should still be counted.
            r#"{"type":"assistant","message":{"id":"msg_no_usage","usage":{"input_tokens":10}}}"#,
            // Missing input_tokens and cache fields; only output_tokens present.
            r#"{"type":"assistant","message":{"id":"msg_partial","usage":{"output_tokens":7}}}"#,
            // Missing message.id still counts.
            r#"{"type":"assistant","message":{"usage":{"cache_read_input_tokens":30,"cache_creation_input_tokens":5}}}"#,
            // Non-numeric token fields default to 0.
            r#"{"type":"assistant","message":{"id":"msg_bad_types","usage":{"input_tokens":"oops","output_tokens":-1}}}"#,
            // Truncated trailing line with "assistant" substring.
            r#"{"type":"assistant","message":{"id":"msg_cut""#,
        ]
        .join("\n");
        assert_eq!(
            sum_transcript(&jsonl),
            TokenTotals {
                input_tokens: 10,
                cache_read_input_tokens: 30,
                cache_creation_input_tokens: 5,
                output_tokens: 7,
            }
        );
    }

    #[test]
    fn record_throttles_and_rewrites_one_line_per_session() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("leader-usage.jsonl");
        let first = Entry {
            session_id: "sess-1".into(),
            adapter: "claude".into(),
            account_key: "default".into(),
            room_key: None,
            tokens: TokenTotals {
                input_tokens: 10,
                cache_read_input_tokens: 20,
                cache_creation_input_tokens: 30,
                output_tokens: 40,
            },
            updated_at: 1_800_000_000,
        };
        assert!(record(&file, &first)?);
        assert_eq!(load(&file), vec![first.clone()]);

        // Within 60 seconds: throttled, no rewrite.
        let too_soon = Entry {
            tokens: TokenTotals {
                input_tokens: 99,
                ..first.tokens
            },
            updated_at: 1_800_000_030,
            ..first.clone()
        };
        assert!(!record(&file, &too_soon)?);
        assert_eq!(load(&file), vec![first.clone()]);

        // Different session appends a second line immediately.
        let other = Entry {
            session_id: "sess-2".into(),
            updated_at: 1_800_000_030,
            ..first.clone()
        };
        assert!(record(&file, &other)?);
        assert_eq!(load(&file), vec![first.clone(), other.clone()]);

        // After 60 seconds: rewrites sess-1's line in place (still 2 lines total).
        let updated = Entry {
            tokens: TokenTotals {
                input_tokens: 50,
                cache_read_input_tokens: 200,
                cache_creation_input_tokens: 30,
                output_tokens: 80,
            },
            updated_at: 1_800_000_060,
            ..first
        };
        assert!(record(&file, &updated)?);
        let raw = fs::read_to_string(&file)?;
        assert_eq!(raw.lines().count(), 2);
        assert_eq!(load(&file), vec![updated, other]);
        Ok(())
    }

    #[test]
    fn session_share_needs_two_matching_readings_in_a_live_period() {
        use crate::burn::{LeaderReading, Sample};
        let now = DateTime::from_timestamp(1_800_000_000, 0).unwrap();
        let sample = |minutes, used, window: &str| Sample {
            at: now - TimeDelta::minutes(minutes),
            window: window.into(),
            used,
            resets_at: Some(now + TimeDelta::hours(1)),
            captured: None,
            leader: Some(LeaderReading {
                session: crate::state::digest(b"one"),
                activity: minutes != 20,
            }),
        };
        let mut samples = [
            sample(20, 12.0, "5 h"),
            sample(10, 15.0, "5 h"),
            sample(5, 17.0, "5 h"),
            sample(5, 60.0, "Weekly"),
        ];
        let share = session_share(&samples, "one", now);
        assert_eq!(share.five_hour, Some(5.0));
        assert_eq!(share.weekly, None);
        assert_eq!(session_share(&samples[1..], "one", now).five_hour, None);
        assert_eq!(session_share(&samples, "two", now), SessionShare::default());
        assert_eq!(
            session_share(&samples, "one", now + TimeDelta::hours(1)),
            SessionShare::default()
        );
        samples[2].resets_at = Some(now + TimeDelta::hours(4));
        assert_eq!(session_share(&samples, "one", now).five_hour, None);
        samples[2].resets_at = samples[1].resets_at;
        samples[1].leader = None;
        assert_eq!(session_share(&samples, "one", now).five_hour, None);
    }

    #[test]
    fn unreadable_shares_are_not_shown() {
        assert_eq!(SessionShare::default().summary(), None);
        let weekly = SessionShare {
            five_hour: None,
            weekly: Some(1.0),
        };
        assert_eq!(weekly.summary().as_deref(), Some("weekly 1.0%"));
        let usage = RoomUsage {
            session: TokenTotals::default(),
            session_share: SessionShare::default(),
            session_updated_at: 0,
            today: TokenTotals::default(),
            week: TokenTotals::default(),
        };
        assert!(!usage.session_summary().contains("quota"));
    }

    #[test]
    fn room_usage_counts_only_the_rooms_sessions_by_window() {
        let now = DateTime::from_timestamp(1_800_000_000, 0).unwrap_or_default();
        let entry = |session: &str, room: Option<&str>, input, age: TimeDelta| Entry {
            session_id: session.into(),
            adapter: "claude".into(),
            account_key: "default".into(),
            room_key: room.map(Into::into),
            tokens: TokenTotals {
                input_tokens: input,
                ..TokenTotals::default()
            },
            updated_at: (now - age).timestamp(),
        };
        let entries = [
            entry("latest", Some("a"), 1, TimeDelta::zero()),
            entry("this week", Some("a"), 2, TimeDelta::days(2)),
            entry("older", Some("a"), 4, TimeDelta::days(8)),
            entry("other room", Some("b"), 8, TimeDelta::zero()),
            entry("no room", None, 16, TimeDelta::zero()),
        ];
        let usage = room_usage(&entries, "a", now).map(|usage| {
            (
                usage.session.input_tokens,
                usage.today.input_tokens,
                usage.week.input_tokens,
            )
        });
        assert_eq!(usage, Some((1, 1, 3)));
        assert_eq!(room_usage(&entries, "c", now), None);
    }

    fn room_entry(session: &str, input: u64, updated_at: i64) -> Entry {
        Entry {
            session_id: session.into(),
            adapter: "claude".into(),
            account_key: "default".into(),
            room_key: Some("a".into()),
            tokens: TokenTotals {
                input_tokens: input,
                ..TokenTotals::default()
            },
            updated_at,
        }
    }

    #[test]
    fn future_sessions_are_neither_latest_nor_counted() {
        let now = DateTime::from_timestamp(1_800_000_000, 0).unwrap_or_default();
        let entries = [
            room_entry("next second", 1, now.timestamp() + 1),
            room_entry("current", 2, now.timestamp()),
            room_entry("earlier", 4, (now - TimeDelta::days(2)).timestamp()),
            room_entry("next week", 8, (now + TimeDelta::days(7)).timestamp()),
        ];
        for account in [None, Some("default")] {
            let found = account_totals(&entries, "a", account, now).map(|(usage, latest)| {
                (
                    latest.session_id.as_str(),
                    usage.session.input_tokens,
                    usage.session_updated_at,
                    usage.today.input_tokens,
                    usage.week.input_tokens,
                )
            });
            assert_eq!(found, Some(("current", 2, now.timestamp(), 2, 6)));
        }

        // A room with only future sessions has no usage.
        let entries = [
            room_entry("next second", 1, now.timestamp() + 1),
            room_entry("next week", 2, (now + TimeDelta::days(7)).timestamp()),
        ];
        for account in [None, Some("default")] {
            assert!(account_totals(&entries, "a", account, now).is_none());
        }
        assert_eq!(room_usage(&entries, "a", now), None);
    }

    #[test]
    fn record_transcript_reads_file_and_skips_when_throttled() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let usage_file = dir.path().join("leader-usage.jsonl");
        let transcript = dir.path().join("transcript.jsonl");
        fs::write(
            &transcript,
            json!({
                "type": "assistant",
                "message": {
                    "id": "m1",
                    "usage": {
                        "input_tokens": 11,
                        "cache_read_input_tokens": 22,
                        "cache_creation_input_tokens": 33,
                        "output_tokens": 44
                    }
                }
            })
            .to_string(),
        )?;
        assert!(record_transcript(
            &usage_file,
            &transcript,
            "sess-a",
            "claude",
            "default",
            None,
            1_800_000_000
        )?);
        // Throttled: even if the transcript path is gone, it returns Ok(false) without reading.
        fs::remove_file(&transcript)?;
        assert!(!record_transcript(
            &usage_file,
            &transcript,
            "sess-a",
            "claude",
            "default",
            None,
            1_800_000_045
        )?);
        let entries = load(&usage_file);
        assert_eq!(entries.len(), 1);
        assert_eq!(
            entries[0].tokens,
            TokenTotals {
                input_tokens: 11,
                cache_read_input_tokens: 22,
                cache_creation_input_tokens: 33,
                output_tokens: 44,
            }
        );
        Ok(())
    }
}
