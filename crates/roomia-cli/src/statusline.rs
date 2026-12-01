use std::{
    env,
    io::{self, Write},
    path::{Path, PathBuf},
};

use chrono::{DateTime, Utc};
use roomia_core::{
    estimates::Estimates,
    jobs::{JobSummary, Status, retain_chair_markers, statusline_jobs},
    quota::{Budgets, account_dir, cache_claude_status, read_claude_account},
    route::{LocalBackend, Settings},
    statusline::{Config, limit_for, medians, overdue, visible_jobs},
};
use serde_json::Value;

pub fn run(explicit: Option<&Path>, no_color: bool) {
    let Ok(input) = serde_json::from_reader::<_, Value>(io::stdin().lock()) else {
        return;
    };
    if !input.is_object() {
        return;
    }
    let Some(room) = discover(explicit, &input) else {
        return;
    };
    let now = Utc::now();
    let home = env::var_os("HOME").map(PathBuf::from);
    if let Some(limits) = input.get("rate_limits")
        && (home.is_some()
            || env::var_os("XDG_CACHE_HOME").is_some_and(|dir| Path::new(&dir).is_absolute()))
    {
        let _ = cache_claude_status(
            home.as_deref().unwrap_or_else(|| Path::new("")),
            limits,
            now,
        );
    }
    let config = Config::load(home.as_deref(), &room);
    let settings = Settings::load(&room).unwrap_or_default();
    let transcript = input["transcript_path"]
        .as_str()
        .filter(|path| !path.is_empty())
        .map(Path::new);
    let jobs = render(
        &room,
        statusline_jobs(&room),
        transcript,
        now,
        config,
        &settings,
        no_color,
    );
    let quota = home
        .as_deref()
        .map(|home| claude_quota(home, &room, &settings, now))
        .unwrap_or_default();
    let line = [jobs, quota]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" · ");
    if !line.is_empty() {
        let _ = writeln!(io::stdout().lock(), "{line}");
    }
}

fn claude_quota(home: &Path, room: &Path, settings: &Settings, now: DateTime<Utc>) -> String {
    let Ok(budgets) = Budgets::load() else {
        return String::new();
    };
    let dir = account_dir("claude", None);
    let account = dir
        .as_deref()
        .and_then(|dir| crate::instances::registered_name("claude", dir))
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
    if limits.is_empty() {
        return String::new();
    }
    let quota = read_claude_account(home, room, dir.as_deref(), now).with_limits(limits);
    let readings = quota
        .windows
        .iter()
        .filter_map(|window| {
            quota
                .limits
                .for_window(window)
                .map(|limit| limit.display(window))
        })
        .collect::<Vec<_>>();
    format!("{account} {}", readings.join(" · "))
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

fn agent_icon(agent: &str, config: Config, settings: &Settings) -> String {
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
        "local" if settings.local_backend() == LocalBackend::Lmstudio => ("\u{f108}", "lm"),
        "local" => ("\u{f2db}", "ll"),
        _ => ("?", "?"),
    };
    let icon = settings
        .icon(agent)
        .unwrap_or(if config.text_icons { text } else { nerd });
    if agent == adapter {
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

fn render(
    room: &Path,
    mut jobs: Vec<JobSummary>,
    transcript: Option<&Path>,
    now: DateTime<Utc>,
    config: Config,
    settings: &Settings,
    no_color: bool,
) -> String {
    let medians = medians(&jobs, now);
    let estimates = Estimates::load(room);
    retain_chair_markers(&mut jobs);
    visible_jobs(&mut jobs, transcript, now, config);
    let paint = |text: &str, color: u16| {
        if no_color {
            text.to_owned()
        } else {
            format!("\x1b[38;5;{color}m{text}\x1b[0m")
        }
    };
    let separator = format!(" {} ", paint("·", 243));
    let hidden = jobs.len().saturating_sub(4);
    let mut entries = jobs
        .iter()
        .take(4)
        .map(|job| {
            let color = match job.status {
                Status::Queued => 243,
                Status::Running | Status::Handoff => {
                    if overdue(job, limit_for(job, &medians, &estimates), now) {
                        214
                    } else {
                        75
                    }
                }
                Status::Done => 107,
                Status::Failed | Status::Timeout => 203,
                Status::LimitHit => 214,
            };
            let elapsed = job.elapsed(now);
            let duration = if elapsed >= 60 {
                format!("{}m{:02}s", elapsed / 60, elapsed % 60)
            } else {
                format!("{elapsed}s")
            };
            let role = job
                .role
                .as_deref()
                .map_or_else(String::new, |role| format!(" ({role})"));
            format!(
                "{} {} {}{role}",
                paint(&agent_icon(&job.agent, config, settings), color),
                paint(&job.marker(), 243),
                duration
            )
        })
        .collect::<Vec<_>>();
    if hidden > 0 {
        entries.push(paint(&format!("+{hidden}"), 243));
    }
    entries.join(&separator)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use chrono::TimeDelta;
    use serde_json::json;

    use super::*;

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
                room.path(),
                statusline_jobs(room.path()),
                None,
                now,
                config,
                &settings,
                no_color,
            )
        };
        assert_eq!(
            line(true),
            "cx 1 10s · gm 2 1m14s · cx Q 2s · cl 6F 2m08s · +2"
        );
        let ansi = line(false);
        for (color, text) in [(75, "cx"), (214, "gm"), (243, "1"), (243, "Q"), (107, "cl")] {
            assert!(ansi.contains(&format!("\x1b[38;5;{color}m{text}\x1b[0m")));
        }
        fs::remove_file(jobs.join("stand.json"))?;
        assert!(line(true).contains("ll 4X"));
        assert!(!line(true).contains("out"));
        Ok(())
    }

    #[test]
    fn uses_agent_icons_and_the_configured_local_backend() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let nerd = Config::default();
        let text = Config {
            text_icons: true,
            ..nerd
        };
        let settings = Settings::default();
        assert_eq!(agent_icon("local", text, &settings), "ll");
        assert_eq!(agent_icon("local", nerd, &settings), "\u{f2db}");
        fs::write(
            dir.path().join("routing.toml"),
            "[local]\nbackend = 'lmstudio'\n[agy]\nicon = 'G'\n[codex2]\nadapter = 'codex'",
        )?;
        let settings = Settings::load(dir.path())?;
        assert_eq!(agent_icon("local", text, &settings), "lm");
        assert_eq!(agent_icon("local", nerd, &settings), "\u{f108}");
        assert_eq!(agent_icon("agy", nerd, &settings), "G");
        assert_eq!(agent_icon("agy", text, &settings), "G");
        assert_eq!(agent_icon("codex2", text, &settings), "cx2");
        assert_eq!(agent_icon("codex2", nerd, &settings), "\u{ec81}2");
        Ok(())
    }
}
