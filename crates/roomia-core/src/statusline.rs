use std::{collections::HashMap, fs, path::Path};

use anyhow::{Result, bail};
use chrono::{DateTime, Utc};

use crate::{
    call_policy::{DEFAULT_TIMEOUT, field},
    estimates::{Estimates, Limit, limit},
    jobs::{JobSummary, Status},
    settings::{self, SettingsFile},
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ModelMode {
    /// Print the model only when it is not the agent's default.
    #[default]
    Auto,
    /// Print the model whenever the job has one.
    Always,
    /// Never print the model.
    Never,
}

impl ModelMode {
    fn parse(value: &str) -> Result<Self> {
        match value {
            "auto" => Ok(Self::Auto),
            "always" => Ok(Self::Always),
            "never" => Ok(Self::Never),
            _ => bail!("model must be auto, always, or never"),
        }
    }
}

#[derive(Clone)]
pub struct Config {
    pub keep_prompts: usize,
    pub keep_minutes: f64,
    pub text_icons: bool,
    /// `dismiss = "leader"`: the leader removes finished jobs with `job_dismiss`.
    pub leader_dismiss: bool,
    /// Minutes an undecided job stays before the automatic rules apply again.
    pub leader_grace_minutes: f64,
    /// `[on_finish] report`: the leader reports unread finishes at the next interaction.
    pub on_finish_report: bool,
    /// `[on_finish] channel`: send background-job notices to a Claude Code leader.
    pub on_finish_channel: bool,
    /// `[on_finish] leave_after`: with `report` on, minutes a finished job stays on the status
    /// line after the leader read its result.
    pub leave_after_read_minutes: f64,
    /// `[statusline] quota = false` hides the leader's quota readings and warnings.
    pub show_quota: bool,
    /// `[statusline] role = false` hides the role in parentheses.
    pub show_role: bool,
    /// `[statusline] chair = false` hides the chair marker.
    pub show_chair: bool,
    /// `[statusline] time = false` hides the elapsed time.
    pub show_time: bool,
    /// `[statusline] account = false` hides the account number in the agent icon.
    pub show_account: bool,
    /// `[statusline] model`: when to print the job's model.
    pub model_mode: ModelMode,
    /// `[statusline.default_models]`: each agent's default model.
    pub default_models: HashMap<String, String>,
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
            on_finish_channel: true,
            leave_after_read_minutes: 2.0,
            show_quota: true,
            show_role: true,
            show_chair: true,
            show_time: true,
            show_account: true,
            model_mode: ModelMode::Auto,
            default_models: HashMap::new(),
        }
    }
}

impl Config {
    pub fn load(home: Option<&Path>, room: &Path) -> Self {
        let mut config = Self::default();
        let mut call_defaults = None;
        if let Some(home) = home {
            let dir = settings::config_dir_for(home);
            if let Ok(text) = fs::read_to_string(dir.join("config.toml")) {
                let _ = config.apply(&text, true);
            }
            if let Ok(file) = SettingsFile::load(&dir.join(settings::FILE_NAME)) {
                if let Some(table) = file.section_toml("on_finish") {
                    config.apply_on_finish(table);
                }
                if let Some(table) = file.section_toml("statusline") {
                    let _ = config.apply_fields(table);
                }
                call_defaults = Some(file.settings().call_defaults.clone());
            }
        }
        if let Ok(text) = fs::read_to_string(room.join("room.toml")) {
            let _ = config.apply(&text, false);
        }
        // An account's `call_defaults.<account>.model` is its default; `[statusline.default_models]` wins.
        if let Some(call_defaults) = call_defaults {
            for (account, entry) in call_defaults {
                if let Some(model) = entry.model {
                    config.default_models.entry(account).or_insert(model);
                }
            }
        }
        config
    }

    /// The model to print for `agent`, shortened to its last path segment. `None` when the mode
    /// or the job's model hides it.
    pub fn shown_model(&self, agent: &str, model: Option<&str>) -> Option<String> {
        let model = model.filter(|model| !model.is_empty())?;
        let short = short_model(model);
        match self.model_mode {
            ModelMode::Always => Some(short.to_owned()),
            ModelMode::Never => None,
            ModelMode::Auto => match self.default_models.get(agent) {
                Some(default) if short.eq_ignore_ascii_case(short_model(default)) => None,
                _ => Some(short.to_owned()),
            },
        }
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

    fn apply(&mut self, text: &str, user_defaults: bool) -> Result<()> {
        let Ok(mut root) = toml::from_str::<toml::Table>(text) else {
            return Ok(());
        };
        let section = root.remove("statusline");
        if let Some(toml::Value::Table(table)) = root.remove("on_finish") {
            self.apply_on_finish(table);
        }
        let mut error = None;
        if user_defaults && let Err(err) = self.apply_fields(root) {
            error = Some(err);
        }
        if let Some(toml::Value::Table(table)) = section
            && let Err(err) = self.apply_fields(table)
        {
            error = Some(err);
        }
        match error {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }

    fn apply_on_finish(&mut self, mut table: toml::Table) {
        if let Ok(Some(value)) = field(&mut table, "report") {
            self.on_finish_report = value;
        }
        if let Ok(Some(value)) = field(&mut table, "channel") {
            self.on_finish_channel = value;
        }
        if let Ok(Some(value)) = field::<f64>(&mut table, "leave_after")
            && value.is_finite()
            && value >= 0.0
        {
            self.leave_after_read_minutes = value;
        }
    }

    fn apply_fields(&mut self, mut table: toml::Table) -> Result<()> {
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
        if let Ok(Some(value)) = field::<bool>(&mut table, "quota") {
            self.show_quota = value;
        }
        if let Ok(Some(value)) = field::<bool>(&mut table, "role") {
            self.show_role = value;
        }
        if let Ok(Some(value)) = field::<bool>(&mut table, "chair") {
            self.show_chair = value;
        }
        if let Ok(Some(value)) = field::<bool>(&mut table, "time") {
            self.show_time = value;
        }
        if let Ok(Some(value)) = field::<bool>(&mut table, "account") {
            self.show_account = value;
        }
        let mut error = None;
        if let Ok(Some(value)) = field::<String>(&mut table, "model") {
            match ModelMode::parse(&value) {
                Ok(mode) => self.model_mode = mode,
                Err(err) => error = Some(err),
            }
        }
        if let Ok(Some(values)) = field::<HashMap<String, String>>(&mut table, "default_models") {
            self.default_models.extend(values);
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
        match error {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }
}

fn short_model(model: &str) -> &str {
    model
        .rsplit(['/', '\\'])
        .find(|segment| !segment.is_empty())
        .unwrap_or(model)
}

fn prompt_cutoff(job: &JobSummary) -> Option<DateTime<Utc>> {
    let finished = job.finished?;
    if job.status == Status::Done {
        Some(finished)
    } else if matches!(
        job.status,
        Status::Failed | Status::Timeout | Status::Blocked
    ) {
        job.seen_at.map(|seen| seen.max(finished))
    } else {
        None
    }
}

/// Recent prompt times in newest-first order, supplied by clients that track them.
pub type PromptHistory<'a> =
    &'a dyn Fn(DateTime<Utc>, DateTime<Utc>, usize) -> Option<Vec<DateTime<Utc>>>;

pub fn visible_jobs(
    jobs: &mut Vec<JobSummary>,
    history: Option<PromptHistory<'_>>,
    now: DateTime<Utc>,
    config: Config,
) {
    // Start this timer when the result is read, whatever its status. Unread jobs follow
    // the visibility rules below.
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
    visible_auto(jobs, history, now, config);
    jobs.extend(kept);
}

fn visible_auto(
    jobs: &mut Vec<JobSummary>,
    history: Option<PromptHistory<'_>>,
    now: DateTime<Utc>,
    config: Config,
) {
    let Some(cutoff) = jobs.iter().filter_map(prompt_cutoff).min() else {
        return;
    };
    let Some(prompts) = history.and_then(|read| read(cutoff, now, config.keep_prompts.max(1)))
    else {
        return;
    };
    jobs.retain(|job| visible(job, &prompts, now, &config));
}

fn visible(
    job: &JobSummary,
    prompts: &[DateTime<Utc>],
    now: DateTime<Utc>,
    config: &Config,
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

/// Median duration of each agent's last ten clean finished jobs (see
/// [`crate::estimates::clean_seconds`]), separately per role.
pub fn medians(jobs: &[JobSummary], now: DateTime<Utc>) -> Medians {
    let mut samples: HashMap<(String, Option<String>), Vec<f64>> = HashMap::new();
    // The job reader orders completed jobs by finish time, newest first.
    for job in jobs {
        if let Some(seconds) = crate::estimates::clean_seconds(job, now) {
            let agent = samples
                .entry((job.agent.clone(), job.role.clone()))
                .or_default();
            if agent.len() < 10 {
                agent.push(seconds);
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

/// The limit from the bare estimate or the agent's role median, without the leader factor or
/// the blend. The status line and job finish use [`crate::estimates::History::limit_for`].
pub fn limit_for(job: &JobSummary, medians: &Medians, estimates: &Estimates) -> Option<Limit> {
    limit(
        job.estimate,
        medians.get(&(job.agent.clone(), job.role.clone())).copied(),
        estimates.series(&job.agent, job.role.as_deref()),
    )
}

pub fn overdue(job: &JobSummary, limit: Option<Limit>, now: DateTime<Utc>) -> bool {
    if !matches!(job.status, Status::Running | Status::Merging) {
        return false;
    }
    // Time in the merge queue does not count: the clock stops when the agent finished.
    let end = match (job.status, job.merge_started) {
        (Status::Merging, Some(merging)) => merging,
        _ => now,
    };
    let elapsed = (end - job.started).num_milliseconds() as f64 / 1000.0;
    if let Some(limit) = limit {
        elapsed > limit.margin_s
    } else {
        elapsed >= 0.8 * job.timeout_seconds.unwrap_or(DEFAULT_TIMEOUT.as_secs_f64())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_800_000_000;

    fn at(seconds_ago: i64) -> DateTime<Utc> {
        DateTime::from_timestamp_secs(NOW - seconds_ago).unwrap()
    }

    fn job(status: Status, started: i64, finished: Option<i64>) -> JobSummary {
        JobSummary {
            role: None,
            model: None,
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
            merge_started: None,
            effort: None,
            error: None,
            merge: None,
        }
    }

    #[test]
    fn hides_finished_jobs_after_prompts_or_the_first_prompt_timer() {
        let config = Config::default();
        let done = job(Status::Done, 3700, Some(3600));
        assert!(visible(&done, &[], at(0), &config)); // Overnight without a prompt.
        assert!(visible(&done, &[at(899)], at(0), &config));
        assert!(!visible(&done, &[at(1), at(900)], at(0), &config));
        assert!(visible(
            &done,
            &[at(10), at(20), at(30), at(40)],
            at(0),
            &config
        ));
        assert!(!visible(
            &done,
            &[at(10), at(20), at(30), at(40), at(50)],
            at(0),
            &config
        ));
        assert!(visible(&done, &[at(3700)], at(0), &config));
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
        config
            .apply("[on_finish]\nreport = false\nleave_after = 5", true)
            .unwrap();
        assert!(!config.on_finish_report && config.leave_after_read_minutes == 5.0);
        config
            .apply("[on_finish]\nreport = true\nleave_after = -1", false)
            .unwrap();
        assert!(config.on_finish_report && config.leave_after_read_minutes == 5.0);
    }

    #[test]
    fn quota_is_shown_unless_the_setting_hides_it() {
        let mut config = Config::default();
        assert!(config.show_quota);
        config.apply("[statusline]\nquota = false", false).unwrap();
        assert!(!config.show_quota);
        config.apply("[statusline]\nquota = true", false).unwrap();
        assert!(config.show_quota);
    }

    #[test]
    fn reads_the_job_line_toggles() -> anyhow::Result<()> {
        let mut config = Config::default();
        assert!(config.show_role && config.show_chair && config.show_time && config.show_account);
        config.apply(
            "[statusline]\nrole = false\nchair = false\ntime = false\naccount = false",
            false,
        )?;
        assert!(!config.show_role);
        assert!(!config.show_chair);
        assert!(!config.show_time);
        assert!(!config.show_account);
        config.apply(
            "[statusline]\nrole = true\nchair = true\ntime = true\naccount = true",
            false,
        )?;
        assert!(config.show_role && config.show_chair && config.show_time && config.show_account);
        Ok(())
    }

    #[test]
    fn call_defaults_models_are_the_defaults_unless_the_statusline_table_overrides()
    -> anyhow::Result<()> {
        let home = tempfile::tempdir()?;
        let room = tempfile::tempdir()?;
        let config_dir = home.path().join(".config/roomia");
        fs::create_dir_all(&config_dir)?;
        fs::write(
            config_dir.join(settings::FILE_NAME),
            r#"{"call_defaults": {"opencode": {"model": "opencode/deepseek-v4.1-flash-free"}, "claude3": {"model": "claude-sonnet-5-5"}}}"#,
        )?;
        fs::write(
            room.path().join("room.toml"),
            "[statusline.default_models]\nclaude3 = 'claude-opus-5-5'\n",
        )?;
        let config = Config::load(Some(home.path()), room.path());
        // call_defaults gives the default, so the same model is hidden.
        assert_eq!(
            config.shown_model("opencode", Some("opencode/deepseek-v4.1-flash-free")),
            None
        );
        // Another model is shown.
        assert_eq!(
            config.shown_model("opencode", Some("other")).as_deref(),
            Some("other")
        );
        // The statusline table wins over call_defaults.
        assert_eq!(config.shown_model("claude3", Some("claude-opus-5-5")), None);
        assert_eq!(
            config
                .shown_model("claude3", Some("claude-sonnet-5-5"))
                .as_deref(),
            Some("claude-sonnet-5-5")
        );
        // No model in call_defaults means no default: any explicit model shows.
        assert_eq!(
            config.shown_model("codex", Some("gpt-6.2-sol")).as_deref(),
            Some("gpt-6.2-sol")
        );
        Ok(())
    }

    #[test]
    fn reads_the_model_setting_and_default_models() -> anyhow::Result<()> {
        let mut config = Config::default();
        assert_eq!(config.model_mode, ModelMode::Auto);
        config.apply(
            "[statusline]\nmodel = 'always'\n[statusline.default_models]\nclaude3 = 'claude-sonnet-5-5'",
            false,
        )?;
        assert_eq!(config.model_mode, ModelMode::Always);
        assert_eq!(
            config.default_models.get("claude3").map(String::as_str),
            Some("claude-sonnet-5-5")
        );
        Ok(())
    }

    #[test]
    fn auto_shows_only_a_model_that_is_not_the_agents_default() {
        let mut config = Config::default();
        config
            .default_models
            .insert("claude3".into(), "claude-sonnet-5-5".into());
        assert_eq!(config.shown_model("claude3", None), None);
        assert_eq!(
            config.shown_model("claude3", Some("anthropic/CLAUDE-SONNET-5-5")),
            None
        );
        assert_eq!(
            config
                .shown_model("claude3", Some("opencode/deepseek-v4.1-flash-free"))
                .as_deref(),
            Some("deepseek-v4.1-flash-free")
        );
        // With no table entry, any explicit model is not the default.
        assert_eq!(
            config.shown_model("codex", Some("openai/gpt-6")).as_deref(),
            Some("gpt-6")
        );
    }

    #[test]
    fn always_shows_a_present_model_and_never_shows_one() -> anyhow::Result<()> {
        let mut config = Config::default();
        config.apply("[statusline]\nmodel = 'always'", false)?;
        assert_eq!(
            config
                .shown_model("claude3", Some("vendor/model"))
                .as_deref(),
            Some("model")
        );
        assert_eq!(config.shown_model("claude3", None), None);
        config.apply("[statusline]\nmodel = 'never'", false)?;
        assert_eq!(config.shown_model("claude3", Some("vendor/model")), None);
        Ok(())
    }

    #[test]
    fn a_bad_model_setting_is_an_error() {
        let mut config = Config::default();
        let error = config
            .apply("[statusline]\nmodel = 'sometimes'", false)
            .unwrap_err();
        assert!(error.to_string().contains("model"));
        assert_eq!(config.model_mode, ModelMode::Auto);
    }

    #[test]
    fn reads_dismiss_settings() {
        let mut config = Config::default();
        config
            .apply("[statusline]\ndismiss = 'leader'\nleader_grace = 30", false)
            .unwrap();
        assert!(config.leader_dismiss && config.leader_grace_minutes == 30.0);
        config
            .apply("[statusline]\ndismiss = 'auto'", false)
            .unwrap();
        assert!(!config.leader_dismiss);
    }

    #[test]
    fn failed_jobs_wait_for_the_first_prompt_after_their_result_is_read() {
        let config = Config::default();
        let prompts = [at(10), at(20), at(30), at(40), at(50)];
        for status in [Status::Failed, Status::Timeout] {
            let mut job = job(status, 5000, Some(4500));
            assert!(visible(&job, &prompts, at(0), &config));
            job.seen_at = Some(at(9));
            assert!(visible(&job, &prompts, at(0), &config));
            assert!(!visible(&job, &[at(2), at(10)], at(0), &config));
        }
        let mut done = job(Status::Done, 100, Some(80));
        done.seen_at = Some(at(25));
        assert!(visible(&done, &[at(30)], at(0), &config));
        assert!(!visible(&done, &[at(20), at(30)], at(0), &config));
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
        assert!(!check(&job(Status::Handoff, 1_000, None)));
    }

    #[test]
    fn medians_are_kept_apart_per_role() {
        let mut history = Vec::new();
        for (role, seconds) in [("viewer", 10), ("operator", 100), ("viewer", 20)] {
            let mut done = job(Status::Done, seconds + 5, Some(5));
            done.role = Some(role.into());
            history.push(done);
        }
        let medians = medians(&history, at(0));
        assert_eq!(medians[&("codex".to_string(), Some("viewer".into()))], 15.0);
        assert_eq!(
            medians[&("codex".to_string(), Some("operator".into()))],
            100.0
        );
        assert!(!medians.contains_key(&("codex".to_string(), None)));
    }

    #[test]
    fn a_learned_factor_raises_the_margin_for_that_agent_and_role_only() {
        let mut history = Vec::new();
        for role in ["viewer", "operator"] {
            let mut done = job(Status::Done, 40, Some(0));
            done.role = Some(role.into());
            history.push(done);
        }
        let medians = medians(&history, at(0));
        let mut table = Estimates::default();
        for _ in 0..5 {
            // Recorded under the old name of the role: it still counts for operator.
            table.record("codex", Some("senior"), false, 2.0);
        }
        let mut running = job(Status::Running, 60, None);
        running.role = Some("operator".into());
        assert_eq!(
            limit_for(&running, &medians, &table).unwrap().margin_s,
            80.0
        );
        assert!(!overdue(
            &running,
            limit_for(&running, &medians, &table),
            at(0)
        ));
        running.role = Some("viewer".into());
        assert!(overdue(
            &running,
            limit_for(&running, &medians, &table),
            at(0)
        ));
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

    #[test]
    fn loads_statusline_from_settings_json_with_config_toml_fallback() -> anyhow::Result<()> {
        let room = tempfile::tempdir()?;

        // Only settings.json.
        let json_only = tempfile::tempdir()?;
        let user = json_only.path().join(".config/roomia");
        fs::create_dir_all(&user)?;
        fs::write(
            user.join("settings.json"),
            r#"{"statusline": {"keep_prompts": 3, "keep_minutes": 9.5, "icons": "text",
                    "dismiss": "leader", "default_models": {"claude": "sonnet"}},
                "on_finish": {"report": false, "leave_after": 4.5}}"#,
        )?;
        let config = Config::load(Some(json_only.path()), room.path());
        assert_eq!(config.keep_prompts, 3);
        assert_eq!(config.keep_minutes, 9.5);
        assert!(config.text_icons);
        assert!(config.leader_dismiss);
        assert_eq!(
            config.default_models.get("claude").map(String::as_str),
            Some("sonnet")
        );
        assert!(!config.on_finish_report);
        assert_eq!(config.leave_after_read_minutes, 4.5);

        // Only config.toml.
        let toml_only = tempfile::tempdir()?;
        let user = toml_only.path().join(".config/roomia");
        fs::create_dir_all(&user)?;
        fs::write(
            user.join("config.toml"),
            "[statusline]\nkeep_prompts = 7\nkeep_minutes = 8.5\nicons = 'text'\n\
             [on_finish]\nreport = false\nchannel = false\n",
        )?;
        let config = Config::load(Some(toml_only.path()), room.path());
        assert_eq!(config.keep_prompts, 7);
        assert_eq!(config.keep_minutes, 8.5);
        assert!(config.text_icons);
        assert!(!config.on_finish_report);
        assert!(!config.on_finish_channel);

        // Both present with a conflict: settings.json wins per key, config.toml fills the rest.
        let both = tempfile::tempdir()?;
        let user = both.path().join(".config/roomia");
        fs::create_dir_all(&user)?;
        fs::write(
            user.join("config.toml"),
            "[statusline]\nkeep_prompts = 7\nkeep_minutes = 8.5\nicons = 'text'\n\
             [statusline.default_models]\nclaude = 'haiku'\ncodex = 'gpt-old'\n\
             [on_finish]\nreport = false\nchannel = false\n",
        )?;
        fs::write(
            user.join("settings.json"),
            r#"{"statusline": {"keep_prompts": 2, "icons": "nerd",
                    "default_models": {"claude": "sonnet"}},
                "on_finish": {"report": true}}"#,
        )?;
        let config = Config::load(Some(both.path()), room.path());
        assert_eq!(config.keep_prompts, 2);
        assert_eq!(config.keep_minutes, 8.5);
        assert!(!config.text_icons);
        assert_eq!(
            config.default_models.get("claude").map(String::as_str),
            Some("sonnet")
        );
        assert_eq!(
            config.default_models.get("codex").map(String::as_str),
            Some("gpt-old")
        );
        assert!(config.on_finish_report);
        assert!(!config.on_finish_channel);
        Ok(())
    }

    #[test]
    fn unrecognized_model_mode_does_not_skip_following_fields() -> anyhow::Result<()> {
        let home = tempfile::tempdir()?;
        let room = tempfile::tempdir()?;
        let user = home.path().join(".config/roomia");
        fs::create_dir_all(&user)?;
        fs::write(
            user.join("config.toml"),
            "[statusline]\nmodel = 'bogus'\nicons = 'text'\n\
             [statusline.default_models]\nclaude = 'sonnet'\n",
        )?;
        let config = Config::load(Some(home.path()), room.path());
        assert_eq!(config.model_mode, ModelMode::Auto);
        assert!(config.text_icons);
        assert_eq!(
            config.default_models.get("claude").map(String::as_str),
            Some("sonnet")
        );
        Ok(())
    }
}
