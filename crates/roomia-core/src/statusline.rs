use std::{
    collections::HashMap,
    fs::{self, File},
    io::{self, Read, Seek, SeekFrom},
    path::Path,
};

use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::Value;

use crate::{
    call_policy::{DEFAULT_TIMEOUT, field},
    estimates::{Estimates, Limit, limit},
    jobs::{JobSummary, Status},
};

#[derive(Clone, Copy)]
pub struct Config {
    pub keep_prompts: usize,
    pub keep_minutes: f64,
    pub text_icons: bool,
    /// `dismiss = "leader"`: the leader removes finished jobs with `job_dismiss`.
    pub leader_dismiss: bool,
    /// Minutes an undecided job stays before the automatic rules apply again.
    pub leader_grace_minutes: f64,
    /// `[on_finish] report`: the leader reports on every finished job (on by default).
    pub on_finish_report: bool,
    /// `[on_finish] leave_after`: with `report` on, minutes a finished job stays on the status
    /// line after the leader read its result.
    pub leave_after_read_minutes: f64,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            keep_prompts: 5,
            keep_minutes: 15.0,
            text_icons: false,
            leader_dismiss: false,
            leader_grace_minutes: 120.0,
            on_finish_report: true,
            leave_after_read_minutes: 2.0,
        }
    }
}

impl Config {
    pub fn load(home: Option<&Path>, room: &Path) -> Self {
        let mut config = Self::default();
        if let Some(home) = home
            && let Ok(text) = fs::read_to_string(home.join(".config/roomia/config.toml"))
        {
            config.apply(&text, true);
        }
        if let Ok(text) = fs::read_to_string(room.join("room.toml")) {
            config.apply(&text, false);
        }
        config
    }

    /// Minutes a finished job can still be on the status line: the timer, or in leader mode the
    /// longer grace if that is bigger.
    pub fn retention_minutes(&self) -> f64 {
        if self.leader_dismiss {
            self.keep_minutes.max(self.leader_grace_minutes)
        } else {
            self.keep_minutes
        }
    }

    fn apply(&mut self, text: &str, user_defaults: bool) {
        let Ok(mut root) = toml::from_str::<toml::Table>(text) else {
            return;
        };
        let section = root.remove("statusline");
        if let Some(toml::Value::Table(mut table)) = root.remove("on_finish") {
            if let Ok(Some(value)) = field(&mut table, "report") {
                self.on_finish_report = value;
            }
            if let Ok(Some(value)) = field::<f64>(&mut table, "leave_after")
                && value.is_finite()
                && value >= 0.0
            {
                self.leave_after_read_minutes = value;
            }
        }
        if user_defaults {
            self.apply_fields(root);
        }
        if let Some(toml::Value::Table(table)) = section {
            self.apply_fields(table);
        }
    }

    fn apply_fields(&mut self, mut table: toml::Table) {
        if let Ok(Some(value)) = field(&mut table, "keep_prompts") {
            self.keep_prompts = value;
        }
        if let Ok(Some(value)) = field::<f64>(&mut table, "keep_minutes")
            && value.is_finite()
            && value >= 0.0
        {
            self.keep_minutes = value;
        }
        match field::<String>(&mut table, "dismiss")
            .ok()
            .flatten()
            .as_deref()
        {
            Some("auto") => self.leader_dismiss = false,
            Some("leader") => self.leader_dismiss = true,
            _ => {}
        }
        if let Ok(Some(value)) = field::<f64>(&mut table, "leader_grace")
            && value.is_finite()
            && value >= 0.0
        {
            self.leader_grace_minutes = value;
        }
        match field::<String>(&mut table, "icons")
            .ok()
            .flatten()
            .as_deref()
        {
            Some("nerd") => self.text_icons = false,
            Some("text") => self.text_icons = true,
            _ => {}
        }
    }
}

fn prompt_cutoff(job: &JobSummary) -> Option<DateTime<Utc>> {
    let finished = job.finished?;
    if job.status == Status::Done {
        Some(finished)
    } else if matches!(job.status, Status::Failed | Status::Timeout) {
        job.seen_at.map(|seen| seen.max(finished))
    } else {
        None
    }
}

pub fn visible_jobs(
    jobs: &mut Vec<JobSummary>,
    transcript: Option<&Path>,
    now: DateTime<Utc>,
    config: Config,
) {
    // When the leader reports on every finished job, a job it has read leaves a little later,
    // whatever its status; an unread failure stays for the rules below.
    if config.on_finish_report {
        let keep = config.leave_after_read_minutes * 60_000.0;
        jobs.retain(|job| {
            let read = job
                .finished
                .filter(|_| !job.status.pending())
                .zip(job.seen_at)
                .map(|(finished, seen)| seen.max(finished));
            read.is_none_or(|read| ((now - read).num_milliseconds() as f64) < keep)
        });
    }
    // In leader mode the leader decides: dismissed jobs go, undecided ones stay
    // until the grace runs out, then the automatic rules below take them.
    let mut kept = Vec::new();
    if config.leader_dismiss {
        let grace = config.leader_grace_minutes * 60.0;
        jobs.retain(|job| {
            if job.status.pending() {
                return true;
            }
            // A dismissal counts even for a record that has no finish time.
            if job.dismissed.is_some() {
                return false;
            }
            let Some(finished) = job.finished else {
                return true;
            };
            if ((now - finished).num_milliseconds() as f64 / 1000.0) < grace {
                kept.push(job.clone());
                return false;
            }
            true
        });
    }
    visible_auto(jobs, transcript, now, config);
    jobs.extend(kept);
}

fn visible_auto(
    jobs: &mut Vec<JobSummary>,
    transcript: Option<&Path>,
    now: DateTime<Utc>,
    config: Config,
) {
    let Some(cutoff) = jobs.iter().filter_map(prompt_cutoff).min() else {
        return;
    };
    let Some(prompts) = transcript
        .and_then(|path| recent_prompts(path, cutoff, now, config.keep_prompts.max(1)).ok())
    else {
        return;
    };
    jobs.retain(|job| visible(job, &prompts, now, config));
}

fn visible(
    job: &JobSummary,
    prompts: &[DateTime<Utc>],
    now: DateTime<Utc>,
    config: Config,
) -> bool {
    let Some(finished) = job.finished.filter(|_| !job.status.pending()) else {
        return true;
    };
    let after_seen = job
        .seen_at
        .is_some_and(|seen| prompts.iter().any(|&prompt| prompt > seen.max(finished)));
    if after_seen {
        return false;
    }
    if job.status != Status::Done {
        return true;
    }
    let after_finish = prompts.iter().take_while(|&&prompt| prompt > finished);
    let count = after_finish.clone().count();
    let Some(first) = after_finish.last() else {
        return true;
    };
    count < config.keep_prompts
        && (now - first).num_milliseconds() as f64 / 60_000.0 < config.keep_minutes
}

pub type Medians = HashMap<(String, Option<String>), f64>;

/// Median duration of each agent's last ten finished jobs, separately per role.
pub fn medians(jobs: &[JobSummary], now: DateTime<Utc>) -> Medians {
    let mut samples: HashMap<(String, Option<String>), Vec<f64>> = HashMap::new();
    // The job reader orders completed jobs by finish time, newest first.
    for job in jobs.iter().filter(|job| job.status == Status::Done) {
        if let Some(finished) = job
            .finished
            .filter(|&finished| finished <= now && finished >= job.started)
        {
            let agent = samples
                .entry((job.agent.clone(), job.role.clone()))
                .or_default();
            if agent.len() < 10 {
                agent.push((finished - job.started).num_milliseconds() as f64 / 1000.0);
            }
        }
    }
    samples
        .into_iter()
        .map(|(key, mut seconds)| {
            seconds.sort_unstable_by(f64::total_cmp);
            let mid = seconds.len() / 2;
            let median = (seconds[(seconds.len() - 1) / 2] + seconds[mid]) / 2.0;
            (key, median)
        })
        .collect()
}

/// The limit a job is measured against, from its estimate or its agent and role history.
pub fn limit_for(job: &JobSummary, medians: &Medians, estimates: &Estimates) -> Option<Limit> {
    limit(
        job.estimate,
        medians.get(&(job.agent.clone(), job.role.clone())).copied(),
        estimates.series(&job.agent, job.role.as_deref()),
    )
}

pub fn overdue(job: &JobSummary, limit: Option<Limit>, now: DateTime<Utc>) -> bool {
    if job.status == Status::Waiting {
        return false;
    }
    let elapsed = (now - job.started).num_milliseconds() as f64 / 1000.0;
    if let Some(limit) = limit {
        elapsed > limit.margin_s
    } else {
        job.status == Status::Running
            && elapsed >= 0.8 * job.timeout_seconds.unwrap_or(DEFAULT_TIMEOUT.as_secs_f64())
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TranscriptUser {
    #[serde(rename = "type")]
    kind: String,
    timestamp: DateTime<Utc>,
    message: Option<Value>,
    #[serde(default)]
    is_meta: bool,
    #[serde(default)]
    is_sidechain: bool,
    #[serde(default)]
    is_compact_summary: bool,
    #[serde(default)]
    is_synthetic: bool,
    tool_use_result: Option<serde::de::IgnoredAny>,
    source_tool_assistant_uuid: Option<serde::de::IgnoredAny>,
}

impl TranscriptUser {
    fn is_prompt(&self) -> bool {
        if self.kind != "user"
            || self.is_meta
            || self.is_sidechain
            || self.is_compact_summary
            || self.is_synthetic
            || self.tool_use_result.is_some()
            || self.source_tool_assistant_uuid.is_some()
        {
            return false;
        }
        let Some(message) = &self.message else {
            return false;
        };
        if message["role"].as_str().is_some_and(|role| role != "user") {
            return false;
        }
        let real_text = |text: &str| {
            let text = text.trim();
            !text.is_empty()
                && ![
                    "<local-command-caveat>",
                    "<local-command-stdout>",
                    "<local-command-stderr>",
                    "<task-notification>",
                ]
                .into_iter()
                .any(|tag| text.starts_with(tag))
        };
        let content = &message["content"];
        content.as_str().is_some_and(real_text)
            || content.as_array().is_some_and(|blocks| {
                !blocks.iter().any(|block| block["type"] == "tool_result")
                    && blocks.iter().any(|block| {
                        block["type"] == "text" && block["text"].as_str().is_some_and(real_text)
                    })
            })
    }
}

#[derive(Deserialize)]
struct TranscriptTime {
    timestamp: DateTime<Utc>,
}

// A removed job needs no older prompts. If fewer than the limit follow a job,
// all of its prompts (including the first) are in this suffix.
fn recent_prompts(
    path: &Path,
    cutoff: DateTime<Utc>,
    now: DateTime<Utc>,
    limit: usize,
) -> io::Result<Vec<DateTime<Utc>>> {
    let mut file = File::open(path)?;
    let mut offset = file.metadata()?.len();
    let mut block = [0; 64 * 1024];
    let mut carry = Vec::new();
    let mut prompts = Vec::new();
    while offset > 0 {
        let size = offset.min(block.len() as u64) as usize;
        offset -= size as u64;
        file.seek(SeekFrom::Start(offset))?;
        file.read_exact(&mut block[..size])?;
        let mut parts = block[..size].rsplit(|&byte| byte == b'\n').peekable();
        while let Some(part) = parts.next() {
            if parts.peek().is_none() && offset != 0 {
                carry.extend(part.iter().rev());
                break;
            }
            let line = if carry.is_empty() {
                part
            } else {
                carry.extend(part.iter().rev());
                carry.reverse();
                &carry
            };
            if let Ok(line) = str::from_utf8(line) {
                if line.contains("\"user\"")
                    && let Ok(entry) = serde_json::from_str::<TranscriptUser>(line)
                    && entry.is_prompt()
                {
                    if entry.timestamp <= cutoff {
                        return Ok(prompts);
                    }
                    if entry.timestamp <= now {
                        prompts.push(entry.timestamp);
                        if prompts.len() == limit {
                            return Ok(prompts);
                        }
                    }
                } else if let Some((_, value)) = line.rsplit_once("\"timestamp\"")
                    && let Some((_, value)) = value.split_once(':')
                    && let Some(Ok(time)) = serde_json::Deserializer::from_str(value)
                        .into_iter::<DateTime<Utc>>()
                        .next()
                    && time <= cutoff
                    && serde_json::from_str::<TranscriptTime>(line)
                        .is_ok_and(|entry| entry.timestamp <= cutoff)
                {
                    return Ok(prompts);
                }
            }
            carry.clear();
        }
    }
    Ok(prompts)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const NOW: i64 = 1_800_000_000;

    fn at(seconds_ago: i64) -> DateTime<Utc> {
        DateTime::from_timestamp_secs(NOW - seconds_ago).unwrap()
    }

    fn job(status: Status, started: i64, finished: Option<i64>) -> JobSummary {
        JobSummary {
            role: None,
            id: "test".into(),
            chair: None,
            vacated_chairs: Default::default(),
            agent: "codex".into(),
            status,
            waiting_on: None,
            started: at(started),
            finished: finished.map(at),
            seen_at: None,
            background: None,
            dismissed: None,
            estimate: None,
            timeout_seconds: Some(100.0),
            pid: None,
            birth: None,
            handoff: false,
        }
    }

    #[test]
    fn hides_finished_jobs_after_prompts_or_the_first_prompt_timer() {
        let config = Config::default();
        let done = job(Status::Done, 3700, Some(3600));
        assert!(visible(&done, &[], at(0), config)); // Overnight without a prompt.
        assert!(visible(&done, &[at(899)], at(0), config));
        assert!(!visible(&done, &[at(1), at(900)], at(0), config));
        assert!(visible(
            &done,
            &[at(10), at(20), at(30), at(40)],
            at(0),
            config
        ));
        assert!(!visible(
            &done,
            &[at(10), at(20), at(30), at(40), at(50)],
            at(0),
            config
        ));
        assert!(visible(&done, &[at(3700)], at(0), config));
    }

    #[test]
    fn leader_mode_hides_dismissed_jobs_and_keeps_the_rest_within_the_grace() {
        let leader = Config {
            leader_dismiss: true,
            ..Config::default()
        };
        let mut dismissed = job(Status::Done, 100, Some(80));
        dismissed.dismissed = Some(at(5));
        let mut undecided = job(Status::Failed, 100, Some(80));
        undecided.id = "other".into();
        let running = job(Status::Running, 10, None);
        let all = vec![dismissed, undecided, running];
        let mut jobs = all.clone();
        visible_jobs(&mut jobs, None, at(0), leader);
        assert_eq!(jobs.len(), 2);
        assert!(jobs.iter().all(|job| job.dismissed.is_none()));
        // Auto mode ignores dismissals.
        let mut jobs = all;
        visible_jobs(&mut jobs, None, at(0), Config::default());
        assert_eq!(jobs.len(), 3);
    }

    #[test]
    fn leader_mode_hides_a_dismissed_terminal_job_without_a_finish_time() {
        let leader = Config {
            leader_dismiss: true,
            ..Config::default()
        };
        let mut dismissed = job(Status::Failed, 100, None);
        dismissed.dismissed = Some(at(5));
        let mut undecided = job(Status::Done, 100, None);
        undecided.id = "other".into();
        let mut running = job(Status::Running, 10, None);
        running.dismissed = Some(at(5));
        let mut jobs = vec![dismissed, undecided, running];
        visible_jobs(&mut jobs, None, at(0), leader);
        let ids = jobs.iter().map(|job| job.id.as_str()).collect::<Vec<_>>();
        assert_eq!(ids, ["other", "test"]);
        assert!(jobs.iter().all(|job| job.status != Status::Failed));
    }

    #[test]
    fn leader_mode_keeps_jobs_for_the_longer_of_the_timer_and_the_grace() {
        let auto = Config::default();
        assert_eq!(auto.retention_minutes(), 15.0);
        let leader = Config {
            leader_dismiss: true,
            ..auto
        };
        assert_eq!(leader.retention_minutes(), 120.0);
        let short = Config {
            leader_grace_minutes: 5.0,
            ..leader
        };
        assert_eq!(short.retention_minutes(), 15.0);
    }

    #[test]
    fn a_read_job_leaves_two_minutes_after_the_leader_read_it() {
        let mut read = job(Status::Done, 600, Some(500));
        read.seen_at = Some(at(119));
        let mut failed = job(Status::Failed, 600, Some(500));
        failed.id = "failed".into();
        failed.seen_at = Some(at(121));
        let mut unread = job(Status::Failed, 600, Some(500));
        unread.id = "unread".into();
        let all = vec![read, failed, unread];
        for leader_dismiss in [false, true] {
            let config = Config {
                leader_dismiss,
                ..Config::default()
            };
            let mut jobs = all.clone();
            visible_jobs(&mut jobs, None, at(0), config);
            let ids = jobs.iter().map(|job| job.id.as_str()).collect::<Vec<_>>();
            assert_eq!(ids, ["test", "unread"]);
        }
        // Without the preference a read job keeps the old rules.
        let off = Config {
            on_finish_report: false,
            ..Config::default()
        };
        let mut jobs = all;
        visible_jobs(&mut jobs, None, at(0), off);
        assert_eq!(jobs.len(), 3);
    }

    #[test]
    fn reads_on_finish_settings() {
        let mut config = Config::default();
        config.apply("[on_finish]\nreport = false\nleave_after = 5", true);
        assert!(!config.on_finish_report && config.leave_after_read_minutes == 5.0);
        config.apply("[on_finish]\nreport = true\nleave_after = -1", false);
        assert!(config.on_finish_report && config.leave_after_read_minutes == 5.0);
    }

    #[test]
    fn reads_dismiss_settings() {
        let mut config = Config::default();
        config.apply("[statusline]\ndismiss = 'leader'\nleader_grace = 30", false);
        assert!(config.leader_dismiss && config.leader_grace_minutes == 30.0);
        config.apply("[statusline]\ndismiss = 'auto'", false);
        assert!(!config.leader_dismiss);
    }

    #[test]
    fn failed_jobs_wait_for_the_first_prompt_after_their_result_is_read() {
        let config = Config::default();
        let prompts = [at(10), at(20), at(30), at(40), at(50)];
        for status in [Status::Failed, Status::Timeout] {
            let mut job = job(status, 5000, Some(4500));
            assert!(visible(&job, &prompts, at(0), config));
            job.seen_at = Some(at(9));
            assert!(visible(&job, &prompts, at(0), config));
            assert!(!visible(&job, &[at(2), at(10)], at(0), config));
        }
        let mut done = job(Status::Done, 100, Some(80));
        done.seen_at = Some(at(25));
        assert!(visible(&done, &[at(30)], at(0), config));
        assert!(!visible(&done, &[at(20), at(30)], at(0), config));
    }

    #[test]
    fn uses_estimate_median_then_eighty_percent_of_timeout() {
        let mut running = job(Status::Running, 80, None);
        let mut history = vec![job(Status::Failed, 3, Some(1))];
        for finish in 2..=11 {
            history.push(job(Status::Done, finish + 30 + finish, Some(finish)));
        }
        history.push(job(Status::Done, 999, Some(12)));
        let medians = medians(&history, at(0));
        assert_eq!(medians[&("codex".to_string(), None)], 36.5);
        let table = Estimates::default();
        let check = |job: &JobSummary| overdue(job, limit_for(job, &medians, &table), at(0));
        assert!(!check(&job(Status::Running, 36, None)));
        assert!(check(&job(Status::Running, 37, None)));
        running.estimate = Some(2.0);
        assert!(!check(&running));
        running.estimate = Some(1.0);
        assert!(overdue(&running, None, at(0)));
        running.estimate = None;
        assert!(overdue(&running, None, at(0)));
        running.started = at(79);
        assert!(!overdue(&running, None, at(0)));
        assert!(!overdue(&job(Status::Handoff, 1_000, None), None, at(0)));
    }

    #[test]
    fn medians_are_kept_apart_per_role() {
        let mut history = Vec::new();
        for (role, seconds) in [("intern", 10), ("senior", 100), ("intern", 20)] {
            let mut done = job(Status::Done, seconds + 5, Some(5));
            done.role = Some(role.into());
            history.push(done);
        }
        let medians = medians(&history, at(0));
        assert_eq!(medians[&("codex".to_string(), Some("intern".into()))], 15.0);
        assert_eq!(
            medians[&("codex".to_string(), Some("senior".into()))],
            100.0
        );
        assert!(!medians.contains_key(&("codex".to_string(), None)));
    }

    #[test]
    fn a_learned_factor_raises_the_margin_for_that_agent_and_role_only() {
        let mut history = Vec::new();
        for role in ["intern", "senior"] {
            let mut done = job(Status::Done, 40, Some(0));
            done.role = Some(role.into());
            history.push(done);
        }
        let medians = medians(&history, at(0));
        let mut table = Estimates::default();
        for _ in 0..5 {
            table.record("codex", Some("senior"), false, 2.0);
        }
        let mut running = job(Status::Running, 60, None);
        running.role = Some("senior".into());
        assert_eq!(
            limit_for(&running, &medians, &table).unwrap().margin_s,
            80.0
        );
        assert!(!overdue(
            &running,
            limit_for(&running, &medians, &table),
            at(0)
        ));
        running.role = Some("intern".into());
        assert!(overdue(
            &running,
            limit_for(&running, &medians, &table),
            at(0)
        ));
    }

    #[test]
    fn reads_real_user_prompts_from_a_jsonl_tail() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("transcript.jsonl");
        let lines = [
            json!({"type":"user","timestamp":at(600),"message":{"role":"user","content":"Old prompt"}}),
            json!({"type":"user","timestamp":at(60),"message":{"role":"user","content":"First prompt"}}),
            json!({"type":"user","timestamp":at(50),"toolUseResult":{"stdout":"x".repeat(70_000)},"message":{"role":"user","content":[{"type":"tool_result","content":"result"}]}}),
            json!({"type":"user","timestamp":at(45),"message":{"role":"user","content":[{"type":"tool_result","content":"result"}]}}),
            json!({"type":"user","timestamp":at(40),"isMeta":true,"message":{"role":"user","content":"Generated"}}),
            json!({"type":"user","timestamp":at(32),"isCompactSummary":true,"message":{"role":"user","content":"Summary"}}),
            json!({"type":"user","timestamp":at(25),"message":{"role":"user","content":[{"type":"image"},{"type":"text","text":"Second prompt"}]}}),
            json!({"type":"assistant","timestamp":at(20),"message":{"content":[{"type":"text","text":"Reply"}]}}),
            json!({"type":"user","timestamp":at(10),"isSidechain":true,"message":{"role":"user","content":"Subagent task"}}),
        ];
        let contents = lines
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(&path, format!("{contents}\n{{broken"))?;
        assert_eq!(recent_prompts(&path, at(100), at(0), 5)?, [at(25), at(60)]);
        assert_eq!(recent_prompts(&path, at(100), at(0), 1)?, [at(25)]);
        Ok(())
    }

    #[test]
    fn room_settings_override_user_defaults_individually() -> anyhow::Result<()> {
        let home = tempfile::tempdir()?;
        let room = tempfile::tempdir()?;
        let user = home.path().join(".config/roomia");
        fs::create_dir_all(&user)?;
        fs::write(
            user.join("config.toml"),
            "[statusline]\nkeep_prompts = 7\nkeep_minutes = 8.5\nicons = 'text'",
        )?;
        fs::write(
            room.path().join("room.toml"),
            "[statusline]\nkeep_minutes = 25\nicons = 'nerd'\n[calls]\nkeep_prompts = 99",
        )?;
        let config = Config::load(Some(home.path()), room.path());
        assert_eq!(config.keep_prompts, 7);
        assert_eq!(config.keep_minutes, 25.0);
        assert!(!config.text_icons);
        Ok(())
    }
}
