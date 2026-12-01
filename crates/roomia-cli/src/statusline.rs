use std::{
    env,
    io::{self, Write},
    path::{Path, PathBuf},
};

use chrono::{DateTime, Utc};
use roomia_core::{
    jobs::{JobSummary, Status, statusline_jobs},
    quota::cache_claude_status,
    route::{LocalBackend, Settings},
    statusline::{Config, medians, overdue, visible_jobs},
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
    let line = render(
        statusline_jobs(&room),
        transcript,
        now,
        config,
        &settings,
        no_color,
    );
    if !line.is_empty() {
        let _ = writeln!(io::stdout().lock(), "{line}");
    }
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

fn agent_icon<'a>(agent: &str, config: Config, settings: &'a Settings) -> &'a str {
    if let Some(icon) = settings.icon(agent) {
        return icon;
    }
    let (nerd, text) = match agent {
        "codex" => ("\u{ec81}", "cx"),
        "claude" => ("\u{ec82}", "cl"),
        "agy" => ("\u{f02ad}", "gm"),
        "opencode" => ("\u{f120}", "oc"),
        "copilot" => ("\u{f09f}", "cp"),
        "local" if settings.local_backend() == LocalBackend::Lmstudio => ("\u{f108}", "lm"),
        "local" => ("\u{f2db}", "ll"),
        _ => ("?", "?"),
    };
    if config.text_icons { text } else { nerd }
}

fn render(
    mut jobs: Vec<JobSummary>,
    transcript: Option<&Path>,
    now: DateTime<Utc>,
    config: Config,
    settings: &Settings,
    no_color: bool,
) -> String {
    let medians = medians(&jobs, now);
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
                Status::Running | Status::Handoff => {
                    if overdue(job, medians.get(&job.agent).copied(), now) {
                        214
                    } else {
                        75
                    }
                }
                Status::Done => 107,
                Status::Failed | Status::Timeout => 203,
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
                paint(agent_icon(&job.agent, config, settings), color),
                paint(&job.id, 243),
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
        for (id, agent, status, started, finished) in [
            ("older", "agy", "running", 74, None),
            ("newer", "codex", "running", 10, None),
            ("done", "claude", "done", 130, Some(2)),
            ("fail", "local", "timeout", 20, Some(5)),
            ("fifth", "opencode", "failed", 30, Some(6)),
            ("out", "agy", "done", 700, Some(600)),
        ] {
            fs::write(
                jobs.join(format!("{id}.json")),
                serde_json::to_vec(&json!({
                    "id": id, "agent": agent, "status": status,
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
            "cx newer 10s · gm older 1m14s · cl done 2m08s · ll fail 15s · +2"
        );
        let ansi = line(false);
        for (color, text) in [
            (75, "cx"),
            (214, "gm"),
            (243, "newer"),
            (107, "cl"),
            (203, "ll"),
        ] {
            assert!(ansi.contains(&format!("\x1b[38;5;{color}m{text}\x1b[0m")));
        }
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
            "[local]\nbackend = 'lmstudio'\n[agy]\nicon = 'G'",
        )?;
        let settings = Settings::load(dir.path())?;
        assert_eq!(agent_icon("local", text, &settings), "lm");
        assert_eq!(agent_icon("local", nerd, &settings), "\u{f108}");
        assert_eq!(agent_icon("agy", nerd, &settings), "G");
        assert_eq!(agent_icon("agy", text, &settings), "G");
        Ok(())
    }
}
