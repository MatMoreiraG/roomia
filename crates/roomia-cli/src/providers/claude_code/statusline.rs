use std::{
    borrow::Cow,
    env,
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

use chrono::{DateTime, Utc};
use roomia_core::{
    quota::{Budgets, cache_claude_status, read_claude_account},
    route::Settings,
};
use serde_json::Value;

use crate::statusline;
use roomia_core::instances::session_account;

pub fn run(explicit: Option<&Path>, no_color: bool) {
    let Some(input) = read_input() else {
        return;
    };
    if !input.is_object() {
        return;
    }
    let now = Utc::now();
    let home = env::var_os("HOME").map(PathBuf::from);
    // The leader's own reading is account data, not room data: save it from any folder, even one
    // without a room, so room_status and the leader briefing see it.
    if let (Some(limits), Some(session_id), Some(total_api_duration_ms)) = (
        input.get("rate_limits"),
        input["session_id"].as_str().filter(|id| !id.is_empty()),
        input["cost"]["total_api_duration_ms"].as_u64(),
    ) && (home.is_some()
        || env::var_os("XDG_CACHE_HOME").is_some_and(|dir| Path::new(&dir).is_absolute()))
    {
        // Keyed by the account the session runs on (an interactive `~/.claude-NAME` session
        // feeds account NAME), so its quota and the leader briefing see the reading.
        let (_, dir) = session_account("claude");
        let base = home.as_deref().unwrap_or_else(|| Path::new(""));
        if cache_claude_status(
            base,
            dir.as_deref(),
            session_id,
            total_api_duration_ms,
            limits,
            now,
        )
        .unwrap_or(false)
        {
            // And in the account's reading history, for the leader's burn rate.
            let saved = roomia_core::quota::read_claude_saved(base, dir.as_deref(), now);
            let _ = roomia_core::burn::record(
                &roomia_core::burn::path(base, "claude", dir.as_deref()),
                &saved,
            );
        }
    }
    report_session(&input);
    let room = discover(explicit, &input);
    record_leader_usage(&input, home.as_deref(), room.as_deref(), now);
    let Some(room) = room else {
        return;
    };
    let settings = Settings::load(&room).unwrap_or_default();
    let transcript = input["transcript_path"]
        .as_str()
        .filter(|path| !path.is_empty())
        .map(Path::new);
    let read_prompts = |cutoff, now, limit| {
        transcript.and_then(|path| super::transcript::recent_prompts(path, cutoff, now, limit).ok())
    };
    statusline::print(
        &room,
        &settings,
        home.as_deref(),
        Some(&read_prompts),
        now,
        no_color,
        || {
            home.as_deref().map_or_else(String::new, |home| {
                claude_quota(home, &room, &settings, now)
            })
        },
    );
}

fn read_input() -> Option<Value> {
    let mut stdin = io::stdin().lock();
    if env::var_os("ROOMIA_APP").is_some()
        && let Some(path) = env::var_os("ROOMIA_APP_RECORD")
    {
        let mut raw = Vec::new();
        stdin.read_to_end(&mut raw).ok()?;
        // The pane can end while a hook is still running. Keep the normal hook updates
        // even if its record directory has already been removed.
        let record = with_compact_window(&raw, configured_compact_window());
        let _ = write_app_record(Path::new(&path), &record);
        serde_json::from_slice(&raw).ok()
    } else {
        serde_json::from_reader(stdin).ok()
    }
}

/// The auto-compact window set in Claude Code's environment, which this hook inherits. The
/// status report itself does not carry it. A window set only in Claude Code's settings or with
/// `--autocompact` is not seen.
fn configured_compact_window() -> Option<u64> {
    let off = |name| {
        env::var_os(name).is_some_and(|value| !matches!(value.to_str(), Some("" | "0" | "false")))
    };
    if off("DISABLE_COMPACT") || off("DISABLE_AUTO_COMPACT") {
        return None;
    }
    env::var("CLAUDE_CODE_AUTO_COMPACT_WINDOW")
        .ok()?
        .parse()
        .ok()
        // Claude Code asks for at least 100000 tokens; what it does with less is not known.
        .filter(|window| *window >= 100_000)
}

/// The app's copy of the report: as received, unless there is a window to tell the app about.
fn with_compact_window(raw: &[u8], window: Option<u64>) -> Cow<'_, [u8]> {
    if let Some(window) = window
        && let Ok(Value::Object(mut report)) = serde_json::from_slice(raw)
    {
        report.insert("roomia_auto_compact_window".into(), window.into());
        if let Ok(record) = serde_json::to_vec(&report) {
            return Cow::Owned(record);
        }
    }
    Cow::Borrowed(raw)
}

fn write_app_record(path: &Path, raw: &[u8]) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
    temporary.write_all(raw)?;
    temporary.persist(path)?;
    Ok(())
}

/// Under a leader `roomia lead` started (its run id is in the environment), keep the leader's
/// record on the session Claude Code reports: `/clear` and `/resume` change it.
fn report_session(input: &Value) {
    if env::var_os(roomia_core::leaders::RUN_VAR).is_none() {
        return;
    }
    let Some(session) = input["session_id"].as_str().filter(|id| !id.is_empty()) else {
        return;
    };
    let transcript = input["transcript_path"]
        .as_str()
        .filter(|path| !path.is_empty())
        .map(Path::new);
    if let Ok(dir) = roomia_core::leaders::directory() {
        let _ = roomia_core::leaders::report_session(&dir, std::process::id(), session, transcript);
    }
}

fn record_leader_usage(
    input: &Value,
    home: Option<&Path>,
    room: Option<&Path>,
    now: DateTime<Utc>,
) {
    if home.is_none()
        && !env::var_os("XDG_CACHE_HOME").is_some_and(|dir| Path::new(&dir).is_absolute())
    {
        return;
    }
    let Some(session_id) = input["session_id"].as_str().filter(|id| !id.is_empty()) else {
        return;
    };
    let Some(transcript) = input["transcript_path"]
        .as_str()
        .filter(|path| !path.is_empty())
        .map(Path::new)
    else {
        return;
    };
    let (_, dir) = session_account("claude");
    let base = home.unwrap_or_else(|| Path::new(""));
    let account_key = roomia_core::leader_usage::account_key(dir.as_deref());
    let _ = roomia_core::leader_usage::record_transcript(
        &roomia_core::leader_usage::path(base),
        transcript,
        session_id,
        "claude",
        &account_key,
        room.map(roomia_core::leader_usage::room_key).as_deref(),
        now.timestamp(),
    );
}

fn claude_quota(home: &Path, room: &Path, settings: &Settings, now: DateTime<Utc>) -> String {
    let budgets = Budgets::load(Some(room));
    let (name, dir) = session_account("claude");
    let account = name
        .or_else(|| {
            settings
                .agents()
                .find(|name| {
                    settings.adapter(name) == Some("claude")
                        && settings.config_dir(name).is_some()
                        && settings.config_dir(name) == dir.as_deref()
                })
                .map(str::to_owned)
        })
        .unwrap_or_else(|| "claude".into());
    let limits = settings.account_limits(room, "claude", &account, dir.as_deref(), &budgets);
    let diagnostics = limits
        .error()
        .into_iter()
        .chain(limits.warning())
        .map(|message| format!("Warning: {message}"))
        .collect::<Vec<_>>();
    let quota = read_claude_account(home, room, dir.as_deref(), now).with_limits(limits);
    let readings = quota
        .windows
        .iter()
        .filter_map(|window| quota.limit_for(window).map(|limit| limit.display(window)))
        .chain(diagnostics)
        .collect::<Vec<_>>();
    if readings.is_empty() {
        return String::new();
    }
    let names = roomia_core::names::Names::load();
    format!("{} {}", names.show(&account), readings.join(" · "))
}

fn discover(explicit: Option<&Path>, input: &Value) -> Option<PathBuf> {
    if let Some(room) = explicit {
        return Some(room.to_owned());
    }
    let root = input["workspace"]["project_dir"]
        .as_str()
        .filter(|path| !path.is_empty())
        .or_else(|| input["cwd"].as_str().filter(|path| !path.is_empty()))?;
    let room = Path::new(root).join(".roomia");
    ["room.toml", "routing.toml"]
        .iter()
        .any(|name| room.join(name).is_file())
        .then_some(room)
}
