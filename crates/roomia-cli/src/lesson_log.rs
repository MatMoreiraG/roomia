use std::{fmt::Write as _, path::Path};

use anyhow::{Context, Result, ensure};
use chrono::Local;
use roomia_core::{
    adapter::Effort,
    jobs::Jobs,
    lessons::{self, Entry, Review},
    quota::config_root,
    room::Room,
    route::{Settings, valid_agent_name},
};
use serde::Serialize;
use serde_json::{Value, json};

use crate::manual;
use roomia_core::instances::Instance;

fn agent(room: &Room, name: &str) -> Result<Instance> {
    ensure!(
        std::env::var_os("ROOMIA_ROLE").is_none(),
        "only the room leader or user can manage lessons"
    );
    ensure!(valid_agent_name(name), "unknown agent {name}");
    Instance::resolve(room, &Settings::load(room.path())?, name)
}

pub fn add(room: &Room, name: &str, text: &str, job: Option<&str>) -> Result<Value> {
    let agent = agent(room, name)?;
    let entry = Entry {
        date: Local::now().date_naive(),
        job: Jobs::new(room).lesson_job(agent.name(), job)?,
        text: lessons::lesson_text(text)?,
        automatic: false,
    };
    lessons::append(room.path(), agent.name(), entry.clone())?;
    Ok(json!({"ok": true, "agent": name, "lesson": entry.text, "entry": entry}))
}

#[derive(Serialize)]
pub struct LessonReview {
    agent: String,
    card: String,
    #[serde(flatten)]
    review: Review,
}

pub fn review(room: &Room, name: &str) -> Result<LessonReview> {
    let agent = agent(room, name)?;
    let card = manual::current_card(room, &agent);
    Ok(LessonReview {
        review: lessons::review(room.path(), agent.name(), &card)?,
        agent: agent.name().to_owned(),
        card,
    })
}

impl LessonReview {
    pub fn display(&self) -> String {
        let review = &self.review;
        let mut output = format!(
            "{} lessons ({}/{} lines)\n",
            self.agent, review.lines, review.max_lines
        );
        for group in &review.groups {
            let found = if group.card_keyword_match {
                "match"
            } else {
                "none"
            };
            let _ = writeln!(
                output,
                "\n{} — {} occurrence(s), {} line, ~{} tokens, card keywords: {found}",
                group.text, group.occurrences, group.lines, group.estimated_tokens
            );
            if group.by_agent.len() > 1 {
                let counts = group
                    .by_agent
                    .iter()
                    .map(|(name, count)| format!("{name} {count}"))
                    .collect::<Vec<_>>();
                let _ = writeln!(output, "  Room counts: {}", counts.join(", "));
            }
            for entry in &group.entries {
                let _ = write!(output, "  {}", entry.date);
                if let Some(job) = &entry.job {
                    let _ = write!(
                        output,
                        ", job {}, model {}, effort {}, role {}",
                        job.job,
                        job.model.as_deref().unwrap_or("unknown"),
                        job.effort.map_or("unknown", Effort::name),
                        job.role.as_deref().unwrap_or("unknown")
                    );
                    if let Some(seconds) = job.seconds {
                        let _ = write!(output, ", {seconds:.2}s");
                    }
                    if let Some(usage) = job.usage {
                        let _ = write!(
                            output,
                            ", {} input ({} cached), {} output",
                            usage.input_tokens, usage.cached_tokens, usage.output_tokens
                        );
                    }
                    if let Some(median) = &job.median {
                        let ratio = |value: Option<f64>| {
                            value.map_or_else(|| "n/a".into(), |value| format!("{value:.1}x"))
                        };
                        let _ = write!(
                            output,
                            ", vs median (n={}): {} input, {} output, {} adapter time",
                            median.earlier_jobs,
                            ratio(median.input_ratio),
                            ratio(median.output_ratio),
                            ratio(median.time_ratio)
                        );
                    }
                }
                output.push('\n');
            }
        }
        let _ = writeln!(output, "\nCurrent card\n{}", self.card);
        if review.archived {
            let _ = writeln!(
                output,
                "\nArchived to agents/{}.lessons.log.old and reset the active log.",
                self.agent
            );
        }
        output
    }
}

pub fn promote(room: &Room, name: &str, text: &str, user: bool) -> Result<Value> {
    let agent = agent(room, name)?;
    let root = if user {
        config_root().context("no config directory (set HOME)")?
    } else {
        room.path().to_owned()
    };
    let path = lessons::promote(&root, agent.name(), text)?;
    Ok(json!({"ok": true, "agent": name, "path": path}))
}

pub fn notices(room: &Path) -> Vec<String> {
    if std::env::var_os("ROOMIA_ROLE").is_some() {
        return Vec::new();
    }
    match lessons::take_notices(room) {
        Ok(notices) => notices,
        Err(error) => {
            eprintln!("warning: could not check lesson logs: {error:#}");
            Vec::new()
        }
    }
}
