use std::{
    env,
    io::{self, Write},
    path::{Path, PathBuf},
};

use chrono::{DateTime, Utc};
use roomia_core::{
    jobs::{JobSummary, Status, statusline_jobs},
    quota::cache_claude_status,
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
    if let Some(limits) = input.get("rate_limits") {
        let home = env::var_os("HOME").map(PathBuf::from);
        if home.is_some()
            || env::var_os("XDG_CACHE_HOME").is_some_and(|dir| Path::new(&dir).is_absolute())
        {
            let _ = cache_claude_status(
                home.as_deref().unwrap_or_else(|| Path::new("")),
                limits,
                now,
            );
        }
    }
    let jobs = statusline_jobs(&room, now);
    if !jobs.is_empty() {
        let _ = writeln!(io::stdout().lock(), "{}", render(&jobs, now, no_color));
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

fn render(jobs: &[JobSummary], now: DateTime<Utc>, no_color: bool) -> String {
    let paint = |text: &str, color: u16| {
        if no_color {
            text.to_owned()
        } else {
            format!("\x1b[38;5;{color}m{text}\x1b[0m")
        }
    };
    let separator = format!(" {} ", paint("·", 243));
    jobs.iter()
        .map(|job| {
            let (symbol, color) = match job.status {
                Status::Running | Status::Handoff => ("⚙", 214),
                Status::Done => ("✓", 107),
                Status::Failed | Status::Timeout => ("✗", 203),
            };
            let elapsed = job.elapsed(now);
            let duration = if elapsed >= 60 {
                format!("{}m{:02}s", elapsed / 60, elapsed % 60)
            } else {
                format!("{elapsed}s")
            };
            format!(
                "{} {} {}",
                paint(&format!("{symbol} {}", job.agent), color),
                paint(&job.id, 243),
                duration
            )
        })
        .collect::<Vec<_>>()
        .join(&separator)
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
                    "started": now - TimeDelta::seconds(started),
                    "finished": finished.map(|age| now - TimeDelta::seconds(age)),
                }))?,
            )?;
        }
        fs::write(jobs.join("bad.json"), "incomplete")?;
        fs::write(jobs.join("newer.log"), "raw content")?;
        let jobs = statusline_jobs(room.path(), now);
        assert_eq!(
            render(&jobs, now, true),
            "⚙ codex newer 10s · ⚙ agy older 1m14s · ✓ claude done 2m08s · ✗ local fail 15s"
        );
        let ansi = render(&jobs, now, false);
        for (color, text) in [
            (214, "⚙ codex"),
            (243, "newer"),
            (107, "✓ claude"),
            (203, "✗ local"),
        ] {
            assert!(ansi.contains(&format!("\x1b[38;5;{color}m{text}\x1b[0m")));
        }
        Ok(())
    }
}
