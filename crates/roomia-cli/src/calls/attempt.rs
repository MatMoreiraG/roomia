use super::*;

/// A named job reply is bound to the session and approvals checked at submission.
#[derive(Default, serde::Serialize, serde::Deserialize)]
pub(super) struct ReplyTarget {
    pub(super) session: String,
    pub(super) fresh: bool,
    pub(super) context_override: bool,
    pub(super) explicit_timeout: bool,
    pub(super) explicit_model: bool,
    pub(super) explicit_effort: bool,
    pub(super) allow_unknown_model: bool,
    pub(super) packet: bool,
    #[serde(default)]
    pub(super) model_card: bool,
    pub(super) role_card: bool,
    pub(super) caps_card: bool,
}

pub(super) struct Attempt {
    pub(super) reply: Option<ReplyTarget>,
    pub(super) agent: Agent,
    pub(super) config: Config,
    pub(super) account_dir: Option<PathBuf>,
    pub(super) limit_only: bool,
    pub(super) model_warning: Option<String>,
}

impl Attempt {
    /// The name the job records for this attempt: the instance, such as `claude2`.
    pub(super) fn instance_name(&self) -> &str {
        self.config.agent(self.agent.name())
    }

    pub(super) fn to_json(&self) -> Value {
        json!({
            "agent": self.agent.name(),
            "reply": self.reply,
            "role": self.config.role,
            "model": self.config.model,
            "args": self.config.args,
            "effort": self.config.effort,
            "estimate": self.config.estimate,
            "override_quota_prediction": self.config.override_quota_prediction,
            "quota_approved": self.config.quota_approved,
            "role_approved": self.config.role_approved,
            "worktree": self.config.worktree,
            "read_only": self.config.read_only,
            "meeting_guest": self.config.meeting_guest,
            "timeout_secs": self.config.timeout.as_secs(),
            "timeout_nanos": self.config.timeout.subsec_nanos(),
            "hard_timeout": self.config.hard_timeout,
            "sessions": self.config.sessions,
            "prompt": self.config.prompt,
            "account": self.config.account,
            "instance": self.config.instance,
            "config_dir": self.config.config_dir,
            "from_saved": self.config.from_saved,
            "account_dir": self.account_dir,
            "limit_only": self.limit_only,
            "model_warning": self.model_warning,
            "worker": self.config.worker,
        })
    }

    pub(super) fn from_json(value: &Value) -> Result<Self> {
        let seconds = value["timeout_secs"]
            .as_u64()
            .context("missing job timeout")?;
        let nanos = value["timeout_nanos"]
            .as_u64()
            .context("missing job timeout nanoseconds")?;
        ensure!(nanos < 1_000_000_000, "invalid job timeout nanoseconds");
        Ok(Self {
            reply: serde_json::from_value(value["reply"].clone())?,
            agent: Agent::parse(value["agent"].as_str().context("missing job agent")?)?,
            limit_only: value["limit_only"] == true,
            model_warning: value["model_warning"].as_str().map(str::to_owned),
            account_dir: serde_json::from_value(value["account_dir"].clone())?,
            config: Config {
                account: value["account"].as_str().map(str::to_owned),
                instance: if value.get("instance").is_some() {
                    value["instance"].as_str().map(str::to_owned)
                } else {
                    value["account"].as_str().map(str::to_owned)
                },
                config_dir: serde_json::from_value(value["config_dir"].clone())?,
                role: value["role"]
                    .as_str()
                    .map(roles::current_name)
                    .map(str::to_owned),
                model: value["model"].as_str().map(str::to_owned),
                args: value
                    .get("args")
                    .map(|args| serde_json::from_value(args.clone()))
                    .transpose()?
                    .unwrap_or_default(),
                effort: serde_json::from_value(value["effort"].clone())?,
                estimate: value["estimate"].as_f64(),
                override_quota_prediction: value["override_quota_prediction"] == true,
                quota_approved: value["quota_approved"] == true,
                role_approved: value["role_approved"] == true,
                worktree: value["worktree"].as_bool(),
                read_only: value["read_only"] == true,
                meeting_guest: value["meeting_guest"] == true,
                timeout: Duration::new(seconds, nanos as u32),
                hard_timeout: value
                    .get("hard_timeout")
                    .map(|limit| serde_json::from_value(limit.clone()))
                    .transpose()?
                    .unwrap_or(roomia_core::call_policy::DEFAULT_HARD_TIMEOUT),
                sessions: value
                    .get("sessions")
                    .map(|options| serde_json::from_value(options.clone()))
                    .transpose()?
                    .unwrap_or_default(),
                prompt: value
                    .get("prompt")
                    .map(|options| serde_json::from_value(options.clone()))
                    .transpose()?
                    .unwrap_or_default(),
                from_saved: value["from_saved"].as_str().map(str::to_owned),
                worker: serde_json::from_value(value["worker"].clone())?,
                ..Config::default()
            },
        })
    }

    /// The receipt check also verifies the session pinned when the call was planned.
    pub(super) fn check_reply(
        &self,
        room: &Room,
        jobs: &Jobs,
        job: &str,
        fresh: bool,
    ) -> Result<()> {
        let saved =
            jobs.session_job_with_costs(job, Some(self.instance_name()), &room.cost_history()?)?;
        let target = self
            .reply
            .as_ref()
            .context("missing recorded reply target")?;
        ensure!(
            saved.session == target.session,
            "the session of job {job} changed"
        );
        self.config
            .finished_session(room, self.agent.name(), job, Some(&target.session), fresh)?;
        Ok(())
    }

    /// A queued reply must still address the same finished session when its chair
    /// becomes available. Only an explicit fresh request can accept a context reset.
    pub(super) fn recheck_reply(
        &mut self,
        room: &Room,
        settings: &Settings,
        instance: &Instance,
        task: &str,
        id: &str,
    ) -> Result<()> {
        let Continue::Job(job) = &self.config.sessions.continuation else {
            return Ok(());
        };
        let target = self
            .reply
            .as_ref()
            .context("missing recorded reply target")?;
        let adapter = self.agent.name();
        let current = settings.call_sessions(instance.name(), &RoomPolicy::load(room.path())?);
        if !target.context_override {
            self.config.sessions.max_context = current.max_context;
        }
        self.config.sessions.on_max_context = current.on_max_context;
        self.config.recheck_worker_login(room, instance)?;
        self.config
            .finished_session(room, adapter, job, Some(&target.session), target.fresh)?;
        recheck_reply_policy(room, instance, &self.config, target, task, id)
    }

    pub(super) fn estimate_warning(&self, policy: &roles::Policy) -> Option<String> {
        let minutes = self.config.estimate?;
        // The role's wall time clamps the hard timeout (`Config::apply_role`); name it, so the
        // estimate is not silently cut short.
        let role = self.config.role.as_deref().and_then(|role| {
            let wall = policy.capabilities(role).ok()?.max_time;
            Some((role, wall))
        });
        estimate_message(
            minutes,
            self.config.agent(self.agent.name()),
            self.config.hard_timeout,
            role,
        )
    }
}

/// The warning for an estimate past the call's hard timeout. The idle timeout only counts
/// silence; the hard cap bounds the whole call. When the role's wall time is what limits the
/// call, the text says the call will be stopped there and what to do about it.
fn estimate_message(
    minutes: f64,
    agent: &str,
    limit: Duration,
    role: Option<(&str, Duration)>,
) -> Option<String> {
    if minutes * 60.0 <= limit.as_secs_f64() {
        return None;
    }
    // Senior and junior use the standard hour, which is the hard timeout itself; only a
    // role with a shorter wall time (intern) clamps the call below it.
    let standard = Duration::from_secs(3600);
    Some(
        match role.filter(|(_, wall)| limit >= *wall && *wall < standard) {
            Some((role, wall)) => format!(
                "Estimate of {minutes}m is above the {role} role's wall time of {}m; {agent} will be stopped at {}m, not clamped quietly. Split the job or call a role with a longer wall time.",
                wall.as_secs_f64() / 60.0,
                wall.as_secs_f64() / 60.0,
            ),
            None => format!(
                "Estimate of {minutes}m exceeds the {agent} hard timeout of {}s.",
                limit.as_secs_f64()
            ),
        },
    )
}

pub fn validate_estimate(minutes: f64) -> Result<f64> {
    ensure!(
        minutes.is_finite() && minutes > 0.0 && (minutes * 60.0).is_finite(),
        "estimate must be a positive number of minutes"
    );
    Ok(minutes)
}

/// Ignore only a known level on an adapter with no separate effort control.
/// Typos and invalid levels on a supported model still go through Choices.
pub(super) fn ignores_effort(adapter: &str, model: Option<&str>, requested: &str) -> bool {
    requested.parse::<Effort>().is_ok() && !Config::takes_effort(adapter, model)
}

/// Put the call's preset on `config`; the values the call passes win. Returns the effort the
/// preset set, if any. One the agent or model does not support is left out without an error.
pub(super) fn apply_preset(
    config: &mut Config,
    instance: &Instance,
    settings: &Settings,
    options: &Options<'_>,
) -> Option<Effort> {
    let preset = options.preset?;
    let explicit = PresetOverrides {
        timeout: options.timeout,
        ..PresetOverrides::default()
    };
    let adapter = instance.adapter().name();
    let values = preset.resolve(explicit, adapter, config.model.as_deref());
    config.sessions.max_context = values.max_context;
    config.prompt.reply_lines = values.reply_lines;
    config.timeout = values.timeout;
    if options.effort.is_some() {
        return None;
    }
    let effort = values.effort.filter(|effort| {
        Choices::load(instance, settings)
            .efforts(config.model.as_deref(), Effort::Max)
            .contains(effort)
    })?;
    config.effort = Some(effort);
    Some(effort)
}

pub fn config(
    agent: &str,
    options: &Options<'_>,
    settings: &Settings,
    policy: &RoomPolicy,
    general: &GeneralSettings,
) -> (Config, Mode) {
    let model = options
        .model
        .clone()
        .or_else(|| settings.default_model(agent, general).map(str::to_owned));
    let (timeout, hard_timeout, mode) = settings.call_limits(agent, policy);
    let mut sessions = settings.call_sessions(agent, policy);
    if let Some(continuation) = &options.continuation {
        sessions.continuation = continuation.clone();
    }
    let mut prompt = settings.call_prompt(agent, policy);
    prompt.report &= !options.no_report;
    if options.packet {
        prompt.notes = Notes::None;
        prompt.reply_lines = 0;
    }
    let config = Config {
        model,
        args: settings.args(agent).to_vec(),
        effort: settings.effort(agent),
        estimate: options.estimate,
        override_quota_prediction: options.override_quota_prediction,
        worktree: options.worktree,
        read_only: options.read_only
            || options.kind.as_deref() == Some("review")
            || options.conversation,
        meeting_guest: options.meeting_guest,
        timeout: options.timeout.unwrap_or(timeout),
        hard_timeout,
        sessions,
        prompt,
        from_saved: options.from_saved.clone(),
        ..Config::default()
    };
    let mode = match options.background {
        Some(true) => Mode::Background,
        Some(false) => Mode::Sync,
        // An MCP continuation waits only when the call passes `background: false`.
        None if options.mcp
            && matches!(
                options.continuation,
                Some(Continue::Job(_) | Continue::Latest(true))
            ) =>
        {
            Mode::Background
        }
        // Another MCP call returns once its job starts unless calls.mode or a routing mode was
        // set; the plain CLI keeps the sync default. A reply to a job waits only when sync was
        // asked for, so `auto` does not hold it.
        None => match mode {
            Some(Mode::Auto) if matches!(options.continuation, Some(Continue::Job(_))) => {
                Mode::Background
            }
            Some(mode) => mode,
            None if options.mcp => Mode::Background,
            None => Mode::Sync,
        },
    };
    (config, mode)
}

#[cfg(test)]
mod tests {
    use super::*;
    use roomia_core::call_policy::{
        Notes, OnMaxContext, PromptOptions, SessionOptions, parse_duration,
    };
    use std::fs;

    #[test]
    fn an_estimate_past_the_role_wall_time_says_so() {
        let wall = Duration::from_secs(900);
        let note = estimate_message(20.0, "opencode", wall, Some(("intern", wall))).unwrap();
        assert!(note.contains("intern role's wall time of 15m"), "{note}");
        assert!(note.contains("20m"), "{note}");
        assert_eq!(
            estimate_message(10.0, "opencode", wall, Some(("intern", wall))),
            None
        );
        // A timeout the user set lower than the role's wall time keeps the plain wording.
        let low = Duration::from_secs(300);
        let note = estimate_message(20.0, "claude", low, Some(("intern", wall))).unwrap();
        assert!(note.contains("hard timeout of 300s"), "{note}");
    }

    #[test]
    fn call_effort_overrides_agent_default_and_survives_the_job_plan() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let _state = crate::temp_state();
        let room = Room::init(dir.path())?;
        fs::write(
            dir.path().join("routing.toml"),
            "[codex]\nargs = ['--search']\neffort = 'medium'\nnotes = 'none'\nreply_lines = 0",
        )?;
        let settings = Settings::load(dir.path())?;
        let policy = RoomPolicy::default();
        let options = Options::default();
        let (defaults, _) = config(
            "agy",
            &options,
            &settings,
            &policy,
            &GeneralSettings::default(),
        );
        assert_eq!(defaults.effort, None);
        let (agent, _) = config(
            "codex",
            &options,
            &settings,
            &policy,
            &GeneralSettings::default(),
        );
        assert_eq!(agent.effort, Some(Effort::Medium));
        let choices = Choices::load(&Instance::resolve(&room, &settings, "codex")?, &settings);
        let mut config = agent;
        config.effort = Some(choices.effort("codex", None, "senior", Effort::Max, "max")?);
        let attempt = Attempt {
            reply: None,
            account_dir: None,
            agent: Agent::Codex,
            config,
            limit_only: false,
            model_warning: None,
        };
        let decoded = Attempt::from_json(&attempt.to_json())?;
        assert_eq!(decoded.config.args, ["--search"]);
        assert_eq!(decoded.config.effort, Some(Effort::Max));
        assert_eq!(
            decoded.config.prompt,
            PromptOptions {
                notes: Notes::None,
                reply_lines: 0,
                report: true,
            }
        );
        // `report: false` / `--no-report` survives the job file of a background call.
        let no_report = Options {
            no_report: true,
            ..Options::default()
        };
        let (config, _) = super::config(
            "codex",
            &no_report,
            &settings,
            &policy,
            &GeneralSettings::default(),
        );
        assert!(!config.prompt.report);
        let attempt = Attempt {
            reply: None,
            account_dir: None,
            agent: Agent::Codex,
            config,
            limit_only: false,
            model_warning: None,
        };
        assert!(!Attempt::from_json(&attempt.to_json())?.config.prompt.report);
        Ok(())
    }

    #[test]
    fn a_meeting_guests_restrictions_survive_the_job_plan() -> Result<()> {
        let dir = tempfile::tempdir()?;
        for meeting_guest in [true, false] {
            let (config, _) = config(
                "codex",
                &Options {
                    meeting_guest,
                    ..Options::default()
                },
                &Settings::load(dir.path())?,
                &RoomPolicy::default(),
                &GeneralSettings::default(),
            );
            let attempt = Attempt {
                reply: None,
                account_dir: None,
                agent: Agent::Codex,
                config,
                limit_only: false,
                model_warning: None,
            };
            let restored = Attempt::from_json(&attempt.to_json())?;
            assert_eq!(restored.config.meeting_guest, meeting_guest);
        }
        Ok(())
    }

    #[test]
    fn resolves_session_settings_and_preserves_them_in_the_job_plan() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = RoomPolicy::load(dir.path())?;
        assert_eq!(room.sessions, SessionOptions::default());
        fs::write(
            dir.path().join("room.toml"),
            "[calls]\nsession = 'continue'\nmax_context = 95000\non_max_context = 'compact'\n",
        )?;
        fs::write(
            dir.path().join("routing.toml"),
            "[codex]\nsession = 'fresh'\nmax_context = 0\non_max_context = 'fresh_summary'\n[claude]\nmax_context = 125000\n",
        )?;
        let settings = Settings::load(dir.path())?;
        let room = RoomPolicy::load(dir.path())?;
        let options = Options::default();
        let session = |agent| {
            config(
                agent,
                &options,
                &settings,
                &room,
                &GeneralSettings::default(),
            )
            .0
            .sessions
        };
        assert_eq!(session("agy"), room.sessions);
        assert_eq!(
            session("claude"),
            SessionOptions {
                continuation: Continue::Latest(true),
                max_context: 125_000,
                on_max_context: OnMaxContext::Compact,
            }
        );
        assert_eq!(
            session("codex"),
            SessionOptions {
                continuation: Continue::Latest(false),
                max_context: 0,
                on_max_context: OnMaxContext::FreshSummary,
            }
        );
        let (config, _) = config(
            "codex",
            &Options {
                continuation: Some(Continue::Latest(true)),
                from_saved: Some("saved1".into()),
                ..Options::default()
            },
            &settings,
            &room,
            &GeneralSettings::default(),
        );
        let attempt = Attempt {
            reply: None,
            account_dir: None,
            agent: Agent::Codex,
            config,
            limit_only: false,
            model_warning: None,
        };
        let restored = Attempt::from_json(&attempt.to_json())?;
        assert_eq!(
            restored.config.sessions.continuation,
            Continue::Latest(true)
        );
        assert_eq!(restored.config.sessions, attempt.config.sessions);
        // A background job keeps where its checkout starts (C13).
        assert_eq!(restored.config.from_saved.as_deref(), Some("saved1"));
        Ok(())
    }

    #[test]
    fn resolves_limits_in_call_agent_room_default_order() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let config_for =
            |agent, model: Option<&str>, timeout, background| -> Result<(Config, Mode)> {
                Ok(config(
                    agent,
                    &Options {
                        model: model.map(str::to_owned),
                        timeout,
                        background,
                        ..Options::default()
                    },
                    &Settings::load(dir.path())?,
                    &RoomPolicy::load(dir.path())?,
                    &GeneralSettings::default(),
                ))
            };
        let (defaults, mode) = config_for("codex", None, None, None)?;
        assert_eq!(defaults.timeout, parse_duration("10m")?);
        assert_eq!(defaults.hard_timeout, parse_duration("60m")?);
        assert_eq!(mode, Mode::Sync);
        fs::write(
            dir.path().join("room.toml"),
            "[calls]\nmode = 'auto'\ntimeout = '30m'\nhard_timeout = '90m'\nnotes = 'brief'\nreply_lines = 3\n",
        )?;
        fs::write(
            dir.path().join("routing.toml"),
            r#"
[codex]
model = "gpt-6.2-sol"
timeout = "40m"
hard_timeout = "3h"
mode = "background"
[local]
timeout = "20h"
hard_timeout = "21h"
reply_lines = 6
"#,
        )?;
        let (room, mode) = config_for("agy", None, None, None)?;
        assert_eq!(room.timeout, parse_duration("30m")?);
        assert_eq!(room.hard_timeout, parse_duration("90m")?);
        assert_eq!(
            room.prompt,
            PromptOptions {
                notes: Notes::Brief,
                reply_lines: 3,
                report: true,
            }
        );
        assert_eq!(mode, Mode::Auto);
        let (agent, mode) = config_for("codex", None, None, None)?;
        assert_eq!(agent.timeout, parse_duration("40m")?);
        assert_eq!(agent.hard_timeout, parse_duration("3h")?);
        assert_eq!(mode, Mode::Background);
        let (override_model, override_mode) = config_for("codex", Some("other"), None, None)?;
        assert_eq!(override_model.model.as_deref(), Some("other"));
        assert_eq!(override_model.timeout, agent.timeout);
        assert_eq!(override_mode, mode);
        let (local, _) = config_for("local", None, None, None)?;
        assert_eq!(local.timeout, parse_duration("20h")?);
        assert_eq!(local.hard_timeout, parse_duration("21h")?);
        assert_eq!(
            local.prompt,
            PromptOptions {
                notes: Notes::Brief,
                reply_lines: 6,
                report: true,
            }
        );
        let timeout = parse_duration("90s")?;
        let (explicit, mode) = config_for("codex", None, Some(timeout), Some(false))?;
        assert_eq!(explicit.timeout, timeout);
        assert_eq!(mode, Mode::Sync);
        fs::write(dir.path().join("routing.toml"), "[codex]\ntimeout = 'bad'")?;
        assert!(
            format!("{:#}", Settings::load(dir.path()).err().unwrap()).contains("routing.toml")
        );
        fs::write(dir.path().join("room.toml"), "[mcp]\nmax_block = 'bad'")?;
        assert!(format!("{:#}", RoomPolicy::load(dir.path()).err().unwrap()).contains("room.toml"));
        Ok(())
    }

    #[test]
    fn ignored_effort_is_distinct_from_a_bad_level_or_a_real_override() {
        for adapter in ["opencode", "devin", "cursor", "local", "copilot"] {
            assert!(ignores_effort(adapter, None, "high"), "{adapter}");
            assert!(!ignores_effort(adapter, None, "typo"));
        }
        assert!(ignores_effort("agy", Some("gemini-4-carbon-low"), "medium"));
        assert!(ignores_effort("copilot", Some("auto"), "high"));
        assert!(!ignores_effort("copilot", Some("gpt"), "high"));
        assert!(!ignores_effort("codex", None, "high"));
    }

    #[test]
    fn mcp_calls_run_in_the_background_unless_a_mode_is_set() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mode_for = |options: &Options<'_>| -> Result<Mode> {
            let (_, mode) = config(
                "codex",
                options,
                &Settings::load(dir.path())?,
                &RoomPolicy::load(dir.path())?,
                &GeneralSettings::default(),
            );
            Ok(mode)
        };
        // call_agent and job_continue (which forwards to it) omit background: background.
        let mcp = Options {
            mcp: true,
            ..Options::default()
        };
        assert_eq!(mode_for(&mcp)?, Mode::Background);
        let continued = Options {
            mcp: true,
            continuation: Some(Continue::Job("abc123".into())),
            ..Options::default()
        };
        assert_eq!(mode_for(&continued)?, Mode::Background);
        // background: false stays the opt-in foreground wait.
        let foreground = Options {
            mcp: true,
            background: Some(false),
            ..Options::default()
        };
        assert_eq!(mode_for(&foreground)?, Mode::Sync);
        // The plain CLI keeps its sync default.
        assert_eq!(mode_for(&Options::default())?, Mode::Sync);
        // An explicit calls.mode wins over the MCP default, room-wide and per agent.
        fs::write(dir.path().join("room.toml"), "[calls]\nmode = 'sync'\n")?;
        assert_eq!(mode_for(&mcp)?, Mode::Sync);
        fs::write(dir.path().join("room.toml"), "")?;
        fs::write(dir.path().join("routing.toml"), "[codex]\nmode = 'auto'\n")?;
        assert_eq!(mode_for(&mcp)?, Mode::Auto);
        // `auto` does not hold a reply to a job; only an explicit sync does.
        assert_eq!(mode_for(&continued)?, Mode::Background);
        let foreground = Options {
            background: Some(false),
            ..continued
        };
        assert_eq!(mode_for(&foreground)?, Mode::Sync);
        // A sync mode does not hold an MCP continuation, by job or latest session.
        fs::write(dir.path().join("routing.toml"), "[codex]\nmode = 'sync'\n")?;
        assert_eq!(mode_for(&mcp)?, Mode::Sync);
        for continuation in [Continue::Job("abc123".into()), Continue::Latest(true)] {
            let omitted = Options {
                mcp: true,
                continuation: Some(continuation.clone()),
                ..Options::default()
            };
            assert_eq!(mode_for(&omitted)?, Mode::Background);
            let foreground = Options {
                background: Some(false),
                ..omitted
            };
            assert_eq!(mode_for(&foreground)?, Mode::Sync);
            // The plain CLI still follows the routing mode.
            let cli = Options {
                continuation: Some(continuation),
                ..Options::default()
            };
            assert_eq!(mode_for(&cli)?, Mode::Sync);
        }
        Ok(())
    }

    #[test]
    fn a_reply_needs_the_exact_recorded_session() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let _state = crate::temp_state();
        let room = Room::init(dir.path().join("room"))?;
        let jobs = Jobs::new(&room);
        let role = Settings::load(room.path())?
            .authorize_role(&roles::Policy::load(&room)?, "codex", "codex", None)?
            .role
            .name();
        let config = |role: &str| Config {
            role: Some(role.into()),
            ..Config::default()
        };
        // The fake adapter answers at once and reports the session it ran in, if any.
        let finished = |role: &str, session: Option<&str>| -> Result<String> {
            let reply = jobs.run_sync_with(
                "codex",
                &config(role),
                "First task",
                |id| {
                    Ok(json!({
                        "id": id, "agent": "codex", "text": "Done", "session_id": session,
                    }))
                },
                Value::clone,
                Submission::default(),
            )?;
            Ok(reply["id"].as_str().context("job id")?.to_owned())
        };
        let attempt = |config| Attempt {
            reply: None,
            account_dir: None,
            agent: Agent::Codex,
            config,
            limit_only: false,
            model_warning: None,
        };
        let refusal = |attempt: &Attempt, job: &str| {
            let error = attempt
                .config
                .finished_session(&room, "codex", job, None, false)
                .unwrap_err();
            format!("{error:#}")
        };
        let job = finished(role, Some("session-1"))?;
        let same = attempt(config(role));
        assert_eq!(
            same.config
                .finished_session(&room, "codex", &job, None, false)?,
            "session-1"
        );
        let mut planned = attempt(config(role));
        planned.config.sessions.continuation = Continue::Job(job.clone());
        planned.reply = Some(ReplyTarget {
            session: "session-1".into(),
            ..ReplyTarget::default()
        });
        let restored = Attempt::from_json(&planned.to_json())?;
        restored.check_reply(&room, &jobs, &job, false)?;
        let path = room.path().join("jobs").join(format!("{job}.json"));
        let mut changed: Value = serde_json::from_slice(&fs::read(&path)?)?;
        changed["session"] = "replacement".into();
        fs::write(&path, serde_json::to_vec(&changed)?)?;
        let error = restored.check_reply(&room, &jobs, &job, true).unwrap_err();
        assert!(error.to_string().contains("changed"), "{error}");
        changed["session"] = "session-1".into();
        fs::write(&path, serde_json::to_vec(&changed)?)?;

        // A newer job with a session never stands in for one that kept none.
        let silent = finished(role, None)?;
        finished(role, Some("session-2"))?;
        let text = refusal(&same, &silent);
        assert!(text.contains("has no session"), "{text}");

        let other = attempt(Config {
            account: Some("codex2".into()),
            ..config(role)
        });
        let text = refusal(&other, &job);
        assert!(text.contains("belongs to a different account"), "{text}");

        let mut worker = WorkerCall::default();
        worker.login = Some(dir.path().join("other"));
        let moved = attempt(Config {
            worker: Some(worker),
            ..config(role)
        });
        let text = refusal(&moved, &job);
        assert!(text.contains("another login folder"), "{text}");

        let changed = if role == "senior" { "junior" } else { "senior" };
        let text = refusal(&same, &finished(changed, Some("session-3"))?);
        assert!(text.contains(&format!("ran as {changed}")), "{text}");
        Ok(())
    }

    #[test]
    fn plain_continue_and_conversation_turns_have_distinct_targets() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let _state = crate::temp_state();
        let room = Room::init(dir.path().join("room"))?;
        let jobs = Jobs::new(&room);
        let config = Config {
            role: Some("junior".into()),
            read_only: true,
            ..Config::default()
        };
        let reply = jobs.run_sync_with(
            "codex",
            &config,
            "First task",
            |id| Ok(json!({"id": id, "text": "Done", "session_id": "session-1"})),
            Value::clone,
            Submission::default(),
        )?;
        let id = reply["id"].as_str().context("job id")?;
        let preview = |conversation, background| {
            call(
                &room,
                "auto",
                "Go on",
                Options {
                    continuation: Some(Continue::Job(id.into())),
                    conversation,
                    background: Some(background),
                    dry_run: true,
                    read_only: true,
                    access: Some(roomia_core::access::JobAccess {
                        read: vec![".".into()],
                        ..Default::default()
                    }),
                    ..Options::default()
                },
            )
        };
        for background in [false, true] {
            let result = preview(false, background)?;
            // A machine without the CLI, such as CI, refuses for that and nothing else.
            let refusals = result["refusals"].as_array().context("refusals")?;
            assert!(
                refusals.iter().all(|refusal| refusal
                    .as_str()
                    .is_some_and(|text| text.contains("not found on PATH"))),
                "{result}"
            );
            assert_eq!(result["agent"], "codex");
        }
        assert!(
            preview(true, false)
                .unwrap_err()
                .to_string()
                .contains("holds no conversation")
        );
        jobs.hold_conversation(id, 2, ConversationOnLimit::Ask)?;
        let turn = preview(true, false)?;
        assert_eq!(turn["id"], id);
        assert_eq!(turn["conversation"]["round_trips"], 1);
        let plain = preview(false, false)?;
        assert_eq!(plain["would_start"], false, "{plain}");
        assert!(plain["refusals"].to_string().contains("open conversation"));
        Ok(())
    }
}
