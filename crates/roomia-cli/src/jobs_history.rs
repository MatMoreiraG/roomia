//! `roomia jobs --history`: every job record of the room, newest first, with the filters of the
//! app's Jobs tab.

use std::{
    io::{self, Write},
    path::Path,
};

use anyhow::Result;
use chrono::Utc;
use roomia_core::{
    jobs::{ReviewTags, Status, review_state},
    room::Room,
    view::{self, JobView},
};

// The history options of `roomia jobs`. Not a doc comment, as on `BriefArgs`.
#[derive(clap::Args)]
pub struct Filters {
    /// List all job records, newest first, instead of the current jobs.
    #[arg(long, conflicts_with = "wait_finish")]
    pub history: bool,
    /// With --history: only jobs in this state (queued, running, waiting, handoff, review,
    /// merging, done, blocked, failed, timeout, limit_hit or stopped_at_limit).
    #[arg(long, requires = "history", value_name = "STATE", value_parser = parse_state)]
    state: Option<Status>,
    /// With --history: only jobs of this agent or account.
    #[arg(long, requires = "history", value_name = "AGENT")]
    agent: Option<String>,
    /// With --history: only jobs with this review tag; auto-cleared jobs are not-reviewed too.
    #[arg(long, requires = "history", value_enum)]
    reviewer: Option<ReviewedBy>,
    /// With --history: only jobs whose id or first task line contains this text, in any case.
    #[arg(long, requires = "history", value_name = "TEXT")]
    text: Option<String>,
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum ReviewedBy {
    Leader,
    User,
    NotReviewed,
    AutoCleared,
}

impl ReviewedBy {
    fn matches(self, tags: ReviewTags) -> bool {
        match self {
            Self::Leader => tags.leader,
            Self::User => tags.user,
            Self::NotReviewed => tags.not_reviewed,
            Self::AutoCleared => tags.auto_cleared,
        }
    }
}

fn parse_state(text: &str) -> Result<Status, String> {
    serde_json::from_value(serde_json::Value::String(text.replace('-', "_")))
        .map_err(|_| format!("unknown job state {text}"))
}

fn review_tags(room: &Room, job: &JobView) -> ReviewTags {
    view::job_file(room, &job.id, "json")
        .ok()
        .and_then(|path| std::fs::read(path).ok())
        .and_then(|record| review_state(&record, job.status))
        .map(|state| state.tags)
        .unwrap_or_default()
}

fn first_line(job: &JobView) -> &str {
    job.full_task
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or_default()
}

/// Read-only: no lock, and unanswered reviews are left as they are.
pub fn run(filters: &Filters, json: bool, room_path: &Path) -> Result<()> {
    let room = Room::open(room_path)?;
    let text = filters
        .text
        .as_deref()
        .map(|text| text.trim().to_lowercase());
    let mut found = Vec::new();
    for job in view::job_history(&room, Utc::now())? {
        if filters.state.is_some_and(|state| job.status != state)
            || filters
                .agent
                .as_ref()
                .is_some_and(|agent| job.agent != *agent)
            || text.as_ref().is_some_and(|text| {
                !job.id.to_lowercase().contains(text)
                    && !first_line(&job).to_lowercase().contains(text)
            })
        {
            continue;
        }
        let tags = review_tags(&room, &job);
        if filters.reviewer.is_some_and(|by| !by.matches(tags)) {
            continue;
        }
        found.push((job, tags));
    }
    let mut out = io::stdout().lock();
    if json {
        let mut rows = Vec::new();
        for (job, tags) in &found {
            let mut row = serde_json::to_value(job)?;
            row["review"] = serde_json::to_value(tags)?;
            rows.push(row);
        }
        writeln!(out, "{}", serde_json::Value::Array(rows))?;
        return Ok(());
    }
    for (job, tags) in &found {
        let status = serde_json::to_value(job.status)?;
        let mut reviewed = Vec::new();
        for (set, label) in [
            (tags.leader, "leader"),
            (tags.user, "user"),
            (tags.not_reviewed, "not-reviewed"),
            (tags.auto_cleared, "auto-cleared"),
        ] {
            if set {
                reviewed.push(label);
            }
        }
        let reviewed = if reviewed.is_empty() {
            String::new()
        } else {
            format!("  [{}]", reviewed.join(", "))
        };
        writeln!(
            out,
            "{}  {}  {}  {}{reviewed}  {}",
            job.id,
            job.started.format("%Y-%m-%d %H:%M UTC"),
            status.as_str().unwrap_or_default(),
            job.agent,
            crate::plain_line(first_line(job))
        )?;
    }
    Ok(())
}
