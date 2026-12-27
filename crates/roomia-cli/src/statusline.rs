use std::{
    env,
    io::{self, Write},
    path::{Path, PathBuf},
};

use anyhow::Result;
use chrono::{DateTime, TimeDelta, Utc};
use roomia_core::{
    estimates::{Estimates, History},
    instances,
    jobs::{Conversation, JobSummary, Status, retain_chair_markers, statusline_jobs},
    names::Names,
    posture::Rules,
    quota::{Budgets, Reading},
    registry::{other_rooms, register_pending},
    route::{LocalBackend, Settings},
    statusline::{Config, PromptHistory, overdue, visible_jobs},
};

use crate::mcp::server_log;

pub fn standalone(room: &Path, no_color: bool) -> Result<()> {
    let home = env::var_os("HOME").map(PathBuf::from);
    let settings = Settings::load(room)?;
    let now = Utc::now();
    print(
        room,
        &settings,
        home.as_deref(),
        None,
        now,
        no_color,
        || {
            let rules = Rules::load(home.as_deref(), room);
            let leader = match instances::leader(room, &settings, &rules, None) {
                Ok(Some(leader)) => leader,
                Ok(None) => return "leader account unknown".into(),
                Err(error) => return error.to_string(),
            };
            let quota = leader.quota(room, &settings, &Budgets::load(Some(room)));
            let names = Names::load();
            let name = names.show(&quota.agent);
            let mut parts: Vec<_> = quota
                .windows
                .iter()
                .filter_map(|window| {
                    if quota.limit_for(window).is_some() {
                        Some(quota.display(window, now))
                    } else if window.used == Reading::Unknown {
                        None
                    } else if leader.adapter().name() == "agy" && window.used != Reading::Limited {
                        let label = if window.name == "Weekly" {
                            "Weekly remaining".to_owned()
                        } else {
                            format!("{} remaining", window.name)
                        };
                        Some(format!(
                            "{label} {}",
                            window.label(leader.adapter().name(), now)
                        ))
                    } else {
                        Some(format!(
                            "{} {}",
                            window.name,
                            window.label(leader.adapter().name(), now)
                        ))
                    }
                })
                .collect();
            if parts.is_empty() {
                parts.push(quota.error.unwrap_or_else(|| "quota unavailable".into()));
            }
            parts.extend(
                quota
                    .limits
                    .error()
                    .into_iter()
                    .chain(quota.limits.warning())
                    .map(|message| format!("Warning: {message}")),
            );
            format!("{name} {}", parts.join(" · "))
        },
    );
    Ok(())
}

pub(crate) fn print(
    room: &Path,
    settings: &Settings,
    home: Option<&Path>,
    history: Option<PromptHistory<'_>>,
    now: DateTime<Utc>,
    no_color: bool,
    read_quota: impl FnOnce() -> String,
) {
    let config = Config::load(home, room);
    let own = statusline_jobs(room);
    let unread = own.iter().filter(|job| job.unread_finish()).count();
    let canonical =
        roomia_core::platform::os::fs::canonicalize(room).unwrap_or_else(|_| room.to_owned());
    register_pending(&canonical, &own, now);
    let mut rooms = vec![Room {
        path: room.to_owned(),
        tag: None,
        jobs: own,
        settings: None,
        since: None,
        config: config.clone(),
    }];
    rooms.extend(
        other_rooms(&canonical, now, |path| {
            retention(&room_config(config.clone(), home, path))
        })
        .into_iter()
        .map(|path| Room::other(path, now, config.clone(), home)),
    );
    let jobs = render(rooms, settings, history, now, config.clone(), no_color);
    let quota = if config.show_quota {
        read_quota()
    } else {
        String::new()
    };
    // The app displays jobs, unread results and quota itself. Keep the hook's work above.
    if env::var_os("ROOMIA_APP").is_some() {
        return;
    }
    let unread = if unread > 0 {
        format!("{unread} unread")
    } else {
        String::new()
    };
    let down = if server_log::killed(room) {
        "roomia tools down, run /mcp".to_owned()
    } else {
        String::new()
    };
    let line = [jobs, unread, down, quota]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" · ");
    if !line.is_empty() {
        let _ = writeln!(io::stdout().lock(), "{line}");
    }
}

fn agent_icon(agent: &str, config: &Config, settings: &Settings) -> String {
    let legacy = settings
        .adapter(agent)
        .is_none()
        .then(|| crate::account::find(agent).ok().flatten())
        .flatten();
    let adapter = settings
        .adapter(agent)
        .or_else(|| legacy.as_ref().map(|account| account.service.as_str()))
        .unwrap_or(agent);
    let (nerd, text) = match adapter {
        "codex" => ("\u{ec81}", "cx"),
        "claude" => ("\u{ec82}", "cl"),
        "agy" => ("\u{f02ad}", "gm"),
        "opencode" => ("\u{f120}", "oc"),
        "copilot" => ("\u{f09f}", "cp"),
        "cursor" => ("\u{f245}", "cu"),
        "devin" => ("\u{f0e7}", "dv"),
        "local" if settings.local_backend() == LocalBackend::Lmstudio => ("\u{f108}", "lm"),
        "local" => ("\u{f2db}", "ll"),
        _ => ("?", "?"),
    };
    let icon = settings
        .icon(agent)
        .unwrap_or(if config.text_icons { text } else { nerd });
    if agent == adapter || !config.show_account {
        return icon.into();
    }
    let suffix = |name: &str| {
        name.strip_prefix(adapter)?
            .parse::<usize>()
            .ok()
            .filter(|n| *n > 1)
    };
    let number = suffix(agent).unwrap_or_else(|| {
        let siblings = || {
            settings
                .agents()
                .filter(|name| *name != adapter && settings.adapter(name) == Some(adapter))
        };
        let largest = siblings().filter_map(suffix).max().unwrap_or(1);
        let position = siblings()
            .filter(|name| suffix(name).is_none() && *name < agent)
            .count();
        largest.saturating_add(position + 1)
    });
    format!("{icon}{number}")
}

/// The jobs of one room, with a short room name when it is not the session's room.
struct Room {
    path: PathBuf,
    tag: Option<String>,
    jobs: Vec<JobSummary>,
    /// Another room's agent settings; the session's room uses those given to `render`.
    settings: Option<Settings>,
    /// For another room, finished jobs older than this are left out.
    since: Option<DateTime<Utc>>,
    /// The session's settings, with the dismiss mode and grace of this room.
    config: Config,
}

/// The session's `config` with the dismiss mode and grace that `room` sets for itself.
fn room_config(session: Config, home: Option<&Path>, room: &Path) -> Config {
    let own = Config::load(home, room);
    Config {
        leader_dismiss: own.leader_dismiss,
        leader_grace_minutes: own.leader_grace_minutes,
        ..session
    }
}

/// How long a finished job of a room with this `config` stays on the status line.
fn retention(config: &Config) -> TimeDelta {
    TimeDelta::milliseconds((config.retention_minutes() * 60_000.0) as i64)
}

impl Room {
    /// Another room, of which the bar shows pending jobs and those that finished within its own
    /// retention: `keep_minutes`, or in its leader mode the longer grace.
    fn other(path: PathBuf, now: DateTime<Utc>, session: Config, home: Option<&Path>) -> Self {
        let config = room_config(session, home, &path);
        Self {
            tag: Some(room_name(&path)),
            jobs: statusline_jobs(&path),
            settings: Some(Settings::load(&path).unwrap_or_default()),
            since: Some(now - retention(&config)),
            config,
            path,
        }
    }
}

/// The project of a room, shortened to twelve characters: the workspace set in `room.toml`, or
/// the folder holding the room when the room folder has a generic name (`.roomia`, `room`).
fn room_name(room: &Path) -> String {
    // A room without a workspace of its own reports its canonical path as the workspace; name it
    // from the path it was found at instead, so a symlinked `.roomia` keeps its project's name.
    let workspace = roomia_core::room::Room::open(room)
        .ok()
        .map(|room| room.workspace())
        .filter(|workspace| {
            roomia_core::platform::os::fs::canonicalize(workspace).ok()
                != roomia_core::platform::os::fs::canonicalize(room).ok()
        });
    let folder = match &workspace {
        Some(workspace) => workspace.as_path(),
        None if room
            .file_name()
            .is_some_and(|name| name == ".roomia" || name == "room") =>
        {
            room.parent().unwrap_or(room)
        }
        None => room,
    };
    let name = folder
        .file_name()
        .map_or_else(|| "room".into(), |name| name.to_string_lossy().into_owned());
    if name.chars().count() > 12 {
        format!("{}…", name.chars().take(11).collect::<String>())
    } else {
        name
    }
}

/// `14s`, or `2m08s` from a minute on.
fn seconds(elapsed: i64) -> String {
    if elapsed >= 60 {
        format!("{}m{:02}s", elapsed / 60, elapsed % 60)
    } else {
        format!("{elapsed}s")
    }
}

/// The 256-colour code of a job stopped at a limit (C13), distinct from failures (203) and
/// refusals before any work (214).
const STOPPED_AT_LIMIT: u16 = 177;

/// `conversation N of M` for a job holding an open conversation (#249): `N` round trips used
/// out of the `M` the agent allows.
fn conversation_text(conversation: Option<&Conversation>) -> Option<String> {
    conversation.map(|conversation| {
        format!(
            "conversation {} of {}",
            conversation.round_trips, conversation.limit
        )
    })
}

/// Where a job's work is, when the status word does not say it (#350).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
    /// The agent stopped: reply and diff readable, not tested, not on the room branch.
    Provisional,
    /// A finished job whose work is on the room branch.
    Landed,
}

impl Stage {
    fn label(self) -> &'static str {
        match self {
            Self::Provisional => "provisional",
            Self::Landed => "landed",
        }
    }
}

/// The colour of a job with a provisional result, apart from running (75) and queued (243).
const PROVISIONAL: u16 = 80;

/// Core decides both when it reads the record. A job closed as accepted, or one that changed
/// nothing, has no stage: nothing of it landed.
fn stage(job: &JobSummary) -> Option<Stage> {
    if job.provisional {
        Some(Stage::Provisional)
    } else if job.landed {
        Some(Stage::Landed)
    } else {
        None
    }
}

fn render(
    rooms: Vec<Room>,
    settings: &Settings,
    history: Option<PromptHistory<'_>>,
    now: DateTime<Utc>,
    config: Config,
    no_color: bool,
) -> String {
    let paint = |text: &str, color: u16| {
        if no_color {
            text.to_owned()
        } else {
            format!("\x1b[38;5;{color}m{text}\x1b[0m")
        }
    };
    let mut entries = Vec::new();
    for (index, mut room) in rooms.into_iter().enumerate() {
        // Chairs, medians and estimates belong to each room.
        let durations = History::new(&room.jobs, now);
        let estimates = Estimates::load(&room.path);
        retain_chair_markers(&mut room.jobs);
        if let Some(since) = room.since {
            room.jobs.retain(|job| {
                job.status.pending() || job.finished.is_some_and(|finished| finished >= since)
            });
        }
        visible_jobs(&mut room.jobs, history, now, room.config);
        let settings = room.settings.as_ref().unwrap_or(settings);
        entries.extend(room.jobs.iter().map(|job| {
            let stage = stage(job);
            let color = match job.status {
                Status::Queued | Status::Waiting | Status::Review => 243,
                Status::Running | Status::Handoff | Status::Merging => {
                    if overdue(job, durations.limit_for(job, &estimates), now) {
                        214
                    } else {
                        75
                    }
                }
                Status::Done => 107,
                Status::Failed | Status::Timeout | Status::Blocked => 203,
                Status::LimitHit => 214,
                // C13: roomia stopped the job at a limit, saved its work and waits for the
                // leader's answer; neither a failure nor a refusal before work.
                Status::StoppedAtLimit => STOPPED_AT_LIMIT,
            };
            // An overdue job keeps its warning colour.
            let color = if stage == Some(Stage::Provisional) && color != 214 {
                PROVISIONAL
            } else {
                color
            };
            // A failure keeps its run time and adds how long ago it failed: `41s (5s)`.
            let failed_for = job
                .finished
                .filter(|_| {
                    matches!(
                        job.status,
                        Status::Failed
                            | Status::Timeout
                            | Status::LimitHit
                            | Status::Blocked
                            | Status::StoppedAtLimit
                    )
                })
                .map(|finished| (now - finished).num_seconds().max(0));
            let duration = match (job.status, failed_for) {
                (Status::Waiting, _) => job.waiting_on.as_ref().map_or_else(
                    || "waiting".into(),
                    |holder| format!("waiting for {holder}"),
                ),
                (_, Some(since)) => format!("{} ({})", seconds(job.elapsed(now)), seconds(since)),
                _ => seconds(job.elapsed(now)),
            };
            // Chairs read as `#1`, and as `project#1` for another room.
            let marker = job.marker();
            let marker = if marker.starts_with(|c: char| c.is_ascii_digit()) {
                format!("#{marker}")
            } else if room.tag.is_some() {
                format!(":{marker}")
            } else {
                marker
            };
            let marker = format!("{}{marker}", room.tag.as_deref().unwrap_or_default());
            let mut parts = vec![paint(&agent_icon(&job.agent, &config, settings), color)];
            if config.show_chair {
                parts.push(paint(&marker, 243));
            }
            if config.show_time {
                parts.push(duration);
            }
            if let Some(model) = config.shown_model(&job.agent, job.model.as_deref()) {
                parts.push(paint(&model, 243));
            }
            let mut text = parts.join(" ");
            if config.show_role
                && let Some(role) = job.role.as_deref()
            {
                text.push_str(&format!(" ({role})"));
            }
            if let Some(stage) = stage {
                text.push_str(&format!(" ({})", stage.label()));
            }
            if let Some(phase) = job.phase() {
                text.push_str(&format!(" ({phase})"));
            }
            if let Some(conversation) = conversation_text(job.conversation.as_ref()) {
                text.push_str(&format!(" ({conversation})"));
            }
            ((job.display_key(), index), text)
        }));
    }
    // Stable, and on equal keys the session's room comes first.
    entries.sort_by_key(|entry| entry.0);
    let hidden = entries.len().saturating_sub(4);
    let mut entries = entries
        .into_iter()
        .take(4)
        .map(|(_, text)| text)
        .collect::<Vec<_>>();
    if hidden > 0 {
        entries.push(paint(&format!("+{hidden}"), 243));
    }
    entries.join(&format!(" {} ", paint("·", 243)))
}

#[cfg(test)]
mod tests {
    use std::fs;

    use chrono::TimeDelta;
    use serde_json::{Value, json};

    use super::*;

    #[test]
    fn an_open_conversation_shows_its_round_trips_of_the_limit() {
        let open = Conversation {
            round_trips: 3,
            limit: 8,
            on_limit: roomia_core::route::ConversationOnLimit::Cancel,
        };
        assert_eq!(
            conversation_text(Some(&open)).as_deref(),
            Some("conversation 3 of 8")
        );
        assert_eq!(conversation_text(None), None);
    }

    #[cfg(unix)]
    #[test]
    fn room_name_keeps_the_project_for_symlinked_rooms_and_projects_named_room()
    -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        // A `.roomia` that links to a room stored elsewhere is named after its project.
        let _state = crate::temp_state();
        let stored = roomia_core::room::Room::init(dir.path().join("store/a1b2"))?;
        fs::create_dir(dir.path().join("proj"))?;
        let link = dir.path().join("proj/.roomia");
        std::os::unix::fs::symlink(stored.path(), &link)?;
        assert_eq!(room_name(&link), "proj");
        // A workspace set in room.toml keeps its own name, even a generic one.
        let project = dir.path().join("room");
        fs::create_dir(&project)?;
        let room = roomia_core::room::Room::init_with_workspace(
            dir.path().join("rooms/room"),
            Some(&project),
        )?;
        assert_eq!(room_name(room.path()), "room");
        Ok(())
    }

    #[test]
    fn provisional_and_landed_jobs_read_apart() -> anyhow::Result<()> {
        let room = tempfile::tempdir()?;
        let jobs = room.path().join("jobs");
        fs::create_dir(&jobs)?;
        let now = DateTime::from_timestamp_secs(1_800_000_000).unwrap();
        let provisional = json!({"at": now, "base": "a", "commit": "b"});
        let write = |id: &str, chair: usize, status: &str, extra: Value| -> anyhow::Result<()> {
            let mut job = json!({
                "id": id, "chair": chair, "agent": "codex", "status": status,
                "started": now - TimeDelta::seconds(30),
                "finished": (status == "done").then_some(now - TimeDelta::seconds(10)),
            });
            for (key, value) in extra.as_object().unwrap() {
                job[key] = value.clone();
            }
            fs::write(jobs.join(format!("{id}.json")), serde_json::to_vec(&job)?)?;
            Ok(())
        };
        // The merge queue stops the clock at 5s, so the job is not overdue.
        write(
            "waits",
            1,
            "merging",
            json!({"provisional": provisional, "merge_started": now - TimeDelta::seconds(25)}),
        )?;
        write(
            "lands",
            2,
            "done",
            json!({
                "provisional": provisional,
                "merge": {"state": "accepted", "from": "a", "to": "c"},
            }),
        )?;
        let config = Config {
            text_icons: true,
            ..Config::default()
        };
        let line = |no_color| {
            render(
                vec![own_room(room.path())],
                &Settings::default(),
                None,
                now,
                config.clone(),
                no_color,
            )
        };
        assert_eq!(line(true), "cx #1M 5s (provisional) · cx #2F 20s (landed)");
        assert!(line(false).contains(&format!("\x1b[38;5;{PROVISIONAL}mcx\x1b[0m")));
        let stage_of = |id: &str| {
            statusline_jobs(room.path())
                .iter()
                .find(|job| job.id == id)
                .and_then(stage)
        };
        for (status, extra, expected) in [
            (
                "running",
                json!({"provisional": provisional}),
                Some(Stage::Provisional),
            ),
            (
                "running",
                json!({"provisional": provisional, "stopping": true}),
                None,
            ),
            ("running", json!({}), None),
            ("running", json!({"provisional": null}), None),
            ("blocked", json!({"provisional": provisional}), None),
            ("queued", json!({"provisional": provisional}), None),
        ] {
            write("waits", 1, status, extra.clone())?;
            assert_eq!(stage_of("waits"), expected, "{status} {extra}");
        }
        for (merge, expected) in [
            (
                json!({"state": "accepted_unverified", "from": "a", "to": "c"}),
                Some(Stage::Landed),
            ),
            (
                json!({
                    "state": "landed_outside",
                    "outside": {"commit": "c", "commit_known": true},
                }),
                Some(Stage::Landed),
            ),
            // `roomia merge close` and the no-change dismissal: accepted, but nothing landed.
            (json!({"state": "accepted", "reason": "no changes"}), None),
            // A job that changed nothing.
            (json!({"state": "accepted", "from": "a", "to": "a"}), None),
            (json!({"state": "cancelled"}), None),
        ] {
            write("lands", 2, "done", json!({"merge": merge}))?;
            assert_eq!(stage_of("lands"), expected, "{merge}");
        }
        assert!(!line(true).contains("landed"), "{}", line(true));
        Ok(())
    }

    #[test]
    fn statusline_appends_merge_phase_text() -> anyhow::Result<()> {
        let room = tempfile::tempdir()?;
        let jobs = room.path().join("jobs");
        fs::create_dir(&jobs)?;
        let now = DateTime::from_timestamp_secs(1_800_000_000).unwrap();
        fs::write(
            jobs.join("working.json"),
            serde_json::to_vec(&json!({
                "id": "working", "chair": 1, "agent": "codex", "status": "merging",
                "started": now - TimeDelta::seconds(30),
                "merge_started": now - TimeDelta::seconds(10),
                "phase": "queued behind abcde",
            }))?,
        )?;
        let line = render(
            vec![own_room(room.path())],
            &Settings::default(),
            None,
            now,
            Config {
                text_icons: true,
                ..Config::default()
            },
            true,
        );
        assert_eq!(line, "cx #1M 20s (queued behind abcde)");
        Ok(())
    }

    #[test]
    fn orders_jobs_and_formats_the_four_most_relevant() -> anyhow::Result<()> {
        let room = tempfile::tempdir()?;
        let jobs = room.path().join("jobs");
        fs::create_dir(&jobs)?;
        let now = DateTime::from_timestamp_secs(1_800_000_000).unwrap();
        for (id, chair, agent, status, started, finished) in [
            ("older", Some(2), "agy", "running", 74, None),
            ("newer", Some(1), "codex", "running", 10, None),
            ("stand", None, "codex", "queued", 2, None),
            ("done", Some(6), "claude", "done", 130, Some(2)),
            ("fail", Some(4), "local", "timeout", 20, Some(5)),
            ("fifth", Some(5), "opencode", "failed", 30, Some(6)),
            ("out", Some(1), "agy", "done", 700, Some(600)),
        ] {
            fs::write(
                jobs.join(format!("{id}.json")),
                serde_json::to_vec(&json!({
                    "id": id, "chair": chair, "agent": agent, "status": status,
                    "estimate": (id == "older").then_some(1.0),
                    "started": now - TimeDelta::seconds(started),
                    "finished": finished.map(|age| now - TimeDelta::seconds(age)),
                }))?,
            )?;
        }
        fs::write(jobs.join("bad.json"), "incomplete")?;
        fs::write(jobs.join("newer.log"), "raw content")?;
        let config = Config {
            text_icons: true,
            ..Config::default()
        };
        let settings = Settings::default();
        let line = |no_color| {
            render(
                vec![own_room(room.path())],
                &settings,
                None,
                now,
                config.clone(),
                no_color,
            )
        };
        // The queued job was queued 2 s ago: its wait is not elapsed time (#349).
        assert_eq!(
            line(true),
            "cx #1 10s · gm #2 1m14s · cx Q 0s · cl #6F 2m08s · +2"
        );
        let ansi = line(false);
        for (color, text) in [
            (75, "cx"),
            (214, "gm"),
            (243, "#1"),
            (243, "Q"),
            (107, "cl"),
        ] {
            assert!(ansi.contains(&format!("\x1b[38;5;{color}m{text}\x1b[0m")));
        }
        fs::remove_file(jobs.join("stand.json"))?;
        // A failure shows its run time and the time since it failed.
        assert!(line(true).contains("ll #4X 15s (5s)"));
        assert!(!line(true).contains("out"));
        // C13: a job stopped at a limit has its own colour and, like a failure, the time since.
        fs::write(
            jobs.join("fail.json"),
            serde_json::to_vec(&json!({
                "id": "fail", "chair": 4, "agent": "local", "status": "stopped_at_limit",
                "started": now - TimeDelta::seconds(20),
                "finished": now - TimeDelta::seconds(5),
            }))?,
        )?;
        assert!(line(true).contains("ll #4X 15s (5s)"), "{}", line(true));
        assert!(line(false).contains(&format!("\x1b[38;5;{STOPPED_AT_LIMIT}mll\x1b[0m")));
        Ok(())
    }

    #[test]
    fn every_job_line_toggle_hides_its_piece_and_auto_shows_the_model() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let now = DateTime::from_timestamp_secs(1_800_000_000).unwrap();
        let room = dir.path().join("room/.roomia");
        let jobs = room.join("jobs");
        fs::create_dir_all(&jobs)?;
        fs::write(room.join("routing.toml"), "[claude3]\nadapter = 'claude'")?;
        fs::write(
            jobs.join("job1.json"),
            serde_json::to_vec(&json!({
                "id": "job1", "chair": 3, "agent": "claude3", "role": "intern",
                "status": "running", "model": "opencode/deepseek-v4.1-flash-free",
                "started": now - TimeDelta::seconds(10),
            }))?,
        )?;
        let settings = Settings::load(&room)?;
        let default = Config {
            text_icons: true,
            ..Config::default()
        };
        let line = |config: Config| {
            render(
                vec![own_room(&room)],
                &settings,
                None,
                now,
                config.clone(),
                true,
            )
        };
        assert_eq!(
            line(default.clone()),
            "cl3 #3 10s DeepSeek v4.1 Flash (intern)"
        );
        assert_eq!(
            line(Config {
                show_role: false,
                ..default.clone()
            }),
            "cl3 #3 10s DeepSeek v4.1 Flash"
        );
        assert_eq!(
            line(Config {
                show_chair: false,
                ..default.clone()
            }),
            "cl3 10s DeepSeek v4.1 Flash (intern)"
        );
        assert_eq!(
            line(Config {
                show_time: false,
                ..default.clone()
            }),
            "cl3 #3 DeepSeek v4.1 Flash (intern)"
        );
        assert_eq!(
            line(Config {
                show_account: false,
                ..default.clone()
            }),
            "cl #3 10s DeepSeek v4.1 Flash (intern)"
        );
        // Auto hides a model equal to the agent's default, and always shows any present model.
        let mut matched = default.clone();
        matched
            .default_models
            .insert("claude3".into(), "deepseek-v4.1-flash-free".into());
        assert_eq!(line(matched), "cl3 #3 10s (intern)");
        let mut always = default.clone();
        always.model_mode = roomia_core::statusline::ModelMode::Always;
        always
            .default_models
            .insert("claude3".into(), "deepseek-v4.1-flash-free".into());
        assert_eq!(line(always), "cl3 #3 10s DeepSeek v4.1 Flash (intern)");
        Ok(())
    }

    /// Id, chair, agent, status, seconds since start and since finish.
    type TestJob<'a> = (&'a str, usize, &'a str, &'a str, i64, Option<i64>);

    fn own_room(path: &Path) -> Room {
        Room {
            path: path.to_owned(),
            tag: None,
            jobs: statusline_jobs(path),
            settings: None,
            since: None,
            config: Config::default(),
        }
    }

    fn write_jobs(room: &Path, now: DateTime<Utc>, jobs: &[TestJob]) -> anyhow::Result<()> {
        let dir = room.join("jobs");
        fs::create_dir_all(&dir)?;
        for &(id, chair, agent, status, started, finished) in jobs {
            fs::write(
                dir.join(format!("{id}.json")),
                serde_json::to_vec(&json!({
                    "id": id, "chair": chair, "agent": agent, "status": status,
                    "started": now - TimeDelta::seconds(started),
                    "finished": finished.map(|age| now - TimeDelta::seconds(age)),
                }))?,
            )?;
        }
        Ok(())
    }

    #[test]
    fn shows_other_rooms_tagged_with_their_folder_name() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let now = DateTime::from_timestamp_secs(1_800_000_000).unwrap();
        let alpha = dir.path().join("alpha/.roomia");
        let beta = dir.path().join("beta/.roomia");
        write_jobs(
            &alpha,
            now,
            &[("mine1", 1, "codex", "done", 300, Some(200))],
        )?;
        write_jobs(
            &beta,
            now,
            &[
                ("run01", 1, "claude", "running", 90, None),
                ("run02", 2, "claude", "running", 30, None),
                ("fresh", 3, "codex", "failed", 400, Some(120)),
                ("stale", 4, "codex", "done", 4000, Some(3600)),
            ],
        )?;
        // The icon of a named instance comes from the other room's routing.
        fs::write(beta.join("routing.toml"), "[helper]\nadapter = 'codex'")?;
        write_jobs(&beta, now, &[("help1", 5, "helper", "running", 5, None)])?;
        let config = Config {
            text_icons: true,
            ..Config::default()
        };
        let rooms = vec![
            own_room(&alpha),
            Room::other(beta.clone(), now, config.clone(), None),
        ];
        let line = render(rooms, &Settings::default(), None, now, config.clone(), true);
        assert_eq!(
            line,
            "cx2 beta#5 5s · cl beta#2 30s · cl beta#1 1m30s · \
             cx beta#3X 4m40s (2m00s) · +1"
        );
        let rooms = vec![
            own_room(&alpha),
            Room::other(beta, now, config.clone(), None),
        ];
        let ansi = render(rooms, &Settings::default(), None, now, config, false);
        assert!(ansi.contains("\x1b[38;5;75mcl\x1b[0m \x1b[38;5;243mbeta#1\x1b[0m"));
        assert!(!ansi.contains("stale") && !ansi.contains("#4"));
        assert_eq!(
            room_name(Path::new("/w/a-very-long-project/.roomia")),
            "a-very-long…"
        );
        assert_eq!(room_name(Path::new("/w/rooms/plain")), "plain");
        assert_eq!(room_name(Path::new("/w/worktree/room")), "worktree");
        // A room with its own workspace is named after that workspace.
        let project = dir.path().join("project");
        fs::create_dir(&project)?;
        let _state = crate::temp_state();
        let room = roomia_core::room::Room::init_with_workspace(
            dir.path().join("rooms/room"),
            Some(&project),
        )?;
        assert_eq!(room_name(room.path()), "project");
        Ok(())
    }

    /// Jobs that finished 30 minutes ago, one of them dismissed, in a room with the given `room.toml`.
    fn finished_room(path: &Path, now: DateTime<Utc>, toml: &str) -> anyhow::Result<()> {
        write_jobs(
            path,
            now,
            &[
                ("keep1", 1, "codex", "done", 2000, Some(1800)),
                ("gone1", 2, "claude", "done", 2000, Some(1800)),
            ],
        )?;
        let file = path.join("jobs/gone1.json");
        let mut job: Value = serde_json::from_slice(&fs::read(&file)?)?;
        job["dismissed"] = json!(now - TimeDelta::seconds(60));
        fs::write(file, serde_json::to_vec(&job)?)?;
        fs::write(path.join("room.toml"), toml)?;
        Ok(())
    }

    fn line_of(rooms: Vec<Room>, now: DateTime<Utc>, config: Config) -> String {
        render(rooms, &Settings::default(), None, now, config, true)
    }

    #[test]
    fn other_rooms_keep_undecided_finished_jobs_for_the_grace_of_leader_mode() -> anyhow::Result<()>
    {
        let dir = tempfile::tempdir()?;
        let now = DateTime::from_timestamp_secs(1_800_000_000).unwrap();
        let sala = dir.path().join("sala/.roomia");
        let chat = dir.path().join("chat/.roomia");
        write_jobs(&sala, now, &[])?;
        finished_room(&chat, now, "[statusline]\ndismiss = 'leader'")?;
        let config = Config {
            text_icons: true,
            ..Config::default()
        };
        // Thirty minutes is past keep_minutes (15) but inside leader_grace (120).
        let other = Room::other(chat.clone(), now, config.clone(), None);
        assert_eq!(other.since, Some(now - TimeDelta::minutes(120)));
        let line = line_of(vec![own_room(&sala), other], now, config.clone());
        assert_eq!(line, "cx chat#1F 3m20s");
        // In auto mode the same job is left out after keep_minutes.
        fs::write(chat.join("room.toml"), "")?;
        let other = Room::other(chat, now, config.clone(), None);
        assert_eq!(other.since, Some(now - TimeDelta::minutes(15)));
        assert_eq!(line_of(vec![own_room(&sala), other], now, config), "");
        Ok(())
    }

    #[test]
    fn other_rooms_use_their_own_dismiss_settings() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let now = DateTime::from_timestamp_secs(1_800_000_000).unwrap();
        let sala = dir.path().join("sala/.roomia");
        let chat = dir.path().join("chat/.roomia");
        write_jobs(&sala, now, &[])?;
        // The session's room is in leader mode with a short grace; the other room is not.
        let session = Config {
            text_icons: true,
            leader_dismiss: true,
            leader_grace_minutes: 5.0,
            ..Config::default()
        };
        finished_room(&chat, now, "")?;
        write_jobs(&chat, now, &[("run01", 3, "codex", "running", 20, None)])?;
        let other = Room::other(chat.clone(), now, session.clone(), None);
        assert!(!other.config.leader_dismiss);
        // Auto mode ignores the dismissal; both jobs inside no window are gone, the running one stays.
        assert_eq!(
            line_of(vec![own_room(&sala), other], now, session.clone()),
            "cx chat#3 20s"
        );
        // The session's room is in auto mode; the other room hides what the leader dismissed.
        let session = Config {
            leader_dismiss: false,
            leader_grace_minutes: 120.0,
            ..session
        };
        fs::write(
            chat.join("room.toml"),
            "[statusline]\ndismiss = 'leader'\nleader_grace = 90",
        )?;
        let other = Room::other(chat, now, session.clone(), None);
        assert!(other.config.leader_dismiss && other.config.leader_grace_minutes == 90.0);
        let line = line_of(vec![own_room(&sala), other], now, session);
        assert_eq!(line, "cx chat#3 20s · cx chat#1F 3m20s");
        Ok(())
    }

    #[test]
    fn uses_agent_icons_and_the_configured_local_backend() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let text = Config::default();
        assert!(text.text_icons);
        let nerd = Config {
            text_icons: false,
            ..text.clone()
        };
        let settings = Settings::default();
        assert_eq!(agent_icon("local", &text, &settings), "ll");
        assert_eq!(agent_icon("local", &nerd, &settings), "\u{f2db}");
        fs::write(
            dir.path().join("routing.toml"),
            "[local]\nbackend = 'lmstudio'\n[agy]\nicon = 'G'\n[codex2]\nadapter = 'codex'",
        )?;
        let settings = Settings::load(dir.path())?;
        assert_eq!(agent_icon("local", &text, &settings), "lm");
        assert_eq!(agent_icon("local", &nerd, &settings), "\u{f108}");
        assert_eq!(agent_icon("agy", &nerd, &settings), "G");
        assert_eq!(agent_icon("agy", &text, &settings), "G");
        assert_eq!(agent_icon("codex2", &text, &settings), "cx2");
        assert_eq!(agent_icon("codex2", &nerd, &settings), "\u{ec81}2");
        Ok(())
    }
}
