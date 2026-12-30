use super::*;

/// Runs the job, or the review decision its record holds, then lets its plan start the task
/// ordered after it, if the job landed.
pub fn run_job(room: &Room, id: &str) -> Result<()> {
    // Why this process ends is recorded for the recovery of its merge queue entry.
    merge_queue::watch_runner(room, id);
    run_work(room, id).inspect_err(|error| {
        merge_queue::runner_ended(&format!("returned an error: {error:#}"));
    })
}

fn run_work(room: &Room, id: &str) -> Result<()> {
    let result = match Jobs::new(room).review_work(id)? {
        Some(ReviewWork::Merge) => merge_queue::run_handed_off_approval(room, id),
        Some(ReviewWork::Revision(note)) => {
            roomia_core::adapter::run_handed_off_send_back(room, id, &note)
        }
        None => run_recorded(room, id),
    };
    crate::plan::advance(room, id);
    result
}

fn run_recorded(room: &Room, id: &str) -> Result<()> {
    Jobs::new(room).run(id, |task, plan| {
        if let Some(turn) = plan.get("conversation_turn") {
            let strict = turn["strict"] == true;
            return roomia_core::adapter::run_conversation_turn(
                room,
                id,
                |instance, config, message| {
                    check_conversation_turn(room, id, instance, config, message, strict)
                },
            );
        }
        let attempts = plan["attempts"]
            .as_array()
            .context("missing job attempts")?
            .iter()
            .map(Attempt::from_json)
            .collect::<Result<Vec<_>>>()?;
        execute(
            room,
            task,
            attempts,
            plan["mcp"] == true || plan["strict"] == true,
            plan["auto"] == true,
            true,
            id,
        )
    })
}

/// The policy and quota checks of a fresh call, on the recorded turn of job `id`: settings,
/// trust, reservations and quota can change after the conversation opened. Nobody can answer a
/// card here, so a turn that needs an approval is refused.
fn check_conversation_turn(
    room: &Room,
    id: &str,
    instance: &Instance,
    config: &mut Config,
    message: &str,
    strict: bool,
) -> Result<()> {
    let name = instance.name();
    let options = Options {
        mcp: strict,
        read_only: true,
        conversation: true,
        access: Jobs::new(room).declared_access(id),
        // The opening call already accepted a model that is not in the agent's list.
        allow_unknown_model: true,
        ..Options::default()
    };
    let settings = Settings::load(room.path())?;
    let cx = CallContext::load(room, settings, name, message, &options)?;
    ensure!(
        cx.settings.conversation(name),
        "{name} does not allow conversations; set conversation = true in its routing table"
    );
    // The model needs no new reason, but a block since the conversation opened holds.
    if let Some(file) = &cx.settings_file
        && let CallVerdict::Refuse { reason } = model_verdict(
            file.settings(),
            instance.account_name(),
            config.model.as_deref(),
            config.effort.map(Effort::name),
        )
    {
        anyhow::bail!(reason);
    }
    let role = config.role.clone();
    authorize_attempt(
        &cx,
        instance,
        0,
        config,
        &options,
        role.as_deref(),
        &mut None,
    )?;
    dispatch_quota(room, &cx.settings, instance, config, strict, false)
}

/// Whether an auto call reads this adapter's quota before it starts, for the same stale-reading
/// and overrun warnings an explicit call gives. These readers only read local files; Copilot's
/// and OpenCode's refresh their reading, so auto routing leaves them to the dispatch check.
pub(super) fn reads_quota_ahead(adapter: Agent) -> bool {
    matches!(
        adapter,
        Agent::Claude | Agent::Codex | Agent::Agy | Agent::Cursor | Agent::Devin
    )
}

/// Record that `agent` failed (`None` for a refusal by roomia's own cap, which may move to another
/// account) and drop the next attempts on any service that already failed, so the retry that
/// follows is on another service.
fn skip_failed_services(
    failed: &mut Vec<Agent>,
    agent: Option<Agent>,
    attempts: &mut std::iter::Peekable<impl Iterator<Item = Attempt>>,
) {
    if let Some(agent) = agent
        && !failed.contains(&agent)
    {
        failed.push(agent);
    }
    while attempts
        .next_if(|next| failed.contains(&next.agent))
        .is_some()
    {}
}

/// A job can wait for a chair longer than a quota reading stays usable. When a cap cannot be
/// verified, refresh the account as `roomia quota --refresh` does. An account already at its cap
/// is left alone. Returns whether a refresh ran so the caller re-reads the quota; the cap check
/// that follows still refuses a reading that stayed stale.
fn refresh_unverified_quota(
    room: &Room,
    settings: &Settings,
    instance: &Instance,
    quota: &Quota,
) -> bool {
    let now = Utc::now();
    if quota.check_reported_caps(Default::default(), now).is_err()
        || quota.check_caps(Default::default(), now).is_ok()
    {
        return false;
    }
    let workspace = room.workspace();
    let selected = std::slice::from_ref(instance);
    if let Err(error) = refresh_quotas(room.path(), &workspace, settings, selected) {
        eprintln!("warning: quota refresh failed: {error:#}");
    }
    for line in refresh_accounts(room.path(), &workspace, settings, selected, false, false) {
        eprintln!("quota refresh: {line}");
    }
    true
}

/// The runner's quota check just before an attempt starts, after any wait for a chair.
fn dispatch_quota(
    room: &Room,
    settings: &Settings,
    instance: &Instance,
    config: &Config,
    mcp: bool,
    auto: bool,
) -> Result<()> {
    let agent = instance.adapter();
    if mcp && auto && agent != Agent::Opencode {
        let budgets = Budgets::load(Some(room.path()));
        let read = || {
            instance
                .quota(room.path(), settings, &budgets)
                .for_model(config.model.as_deref())
        };
        let mut quota = read();
        if refresh_unverified_quota(room, settings, instance, &quota) {
            quota = read();
        }
        quota.check_limits().and_then(|()| check_quota(&quota))
    } else if !auto {
        // A queued explicit job can wait while quota fills: recheck before it starts.
        let budgets = Budgets::load(Some(room.path()));
        let read = || {
            instance
                .quota_for_call(
                    room.path(),
                    settings,
                    &budgets,
                    roomia_core::view::Mode::Refresh,
                    config.model.as_deref(),
                )
                .for_model(config.model.as_deref())
        };
        let mut quota = read();
        if refresh_unverified_quota(room, settings, instance, &quota) {
            quota = read();
        }
        quota.check_limits().and_then(|()| {
            if mcp {
                check_quota(&quota)
            } else {
                quota.check_limited()
            }
        })
    } else {
        Ok(())
    }
}

pub(super) fn execute(
    room: &Room,
    task: &str,
    attempts: Vec<Attempt>,
    mcp: bool,
    auto: bool,
    background: bool,
    id: &str,
) -> Result<Value> {
    let first_line = task.lines().next().unwrap_or_default();
    let settings = Settings::load(room.path())?;
    let policy = RoomPolicy::load(room.path())?;
    let mut failed = Vec::new();
    let first = attempts.first().map(|attempt| attempt.agent);
    let mut remaining = attempts
        .iter()
        .take_while(|attempt| !attempt.limit_only)
        .enumerate()
        .filter(|(index, attempt)| {
            *index == 0 || policy.account_failover || Some(attempt.agent) != first
        })
        .count();
    let mut failures = Vec::new();
    let mut limit_hit = false;
    let mut attempts = attempts.into_iter().peekable();
    while let Some(mut attempt) = attempts.next() {
        let agent = attempt.agent;
        let config = &mut attempt.config;
        let instance = Instance::resolve(room, &settings, config.agent(agent.name()))?;
        let mut current = Config::default();
        instance.configure(&mut current);
        let legacy_plan = config.config_dir.is_none() && config.account.is_some();
        ensure!(
            instance.adapter() == agent
                && config.account == current.account
                && (legacy_plan || config.config_dir == current.config_dir)
                && attempt
                    .account_dir
                    .as_ref()
                    .is_none_or(|dir| Some(dir) == current.account_dir(agent.name()).as_ref()),
            "agent {} changed since the job was queued; submit the job again",
            instance.name()
        );
        instance.configure(config);
        let name = instance.name();
        if let Some(warning) = &attempt.model_warning {
            Jobs::new(room).append_warning(id, warning.clone())?;
        }
        if background {
            jobs::check_cancelled()?;
        }
        let chair = Jobs::new(room).attempt(id, agent.name(), config)?;
        let available = dispatch_quota(room, &settings, &instance, config, mcp, auto);
        let (result, retry_safe) = match available {
            Ok(()) => {
                instance.bind_login(config)?;
                config.hidden_account_dirs.extend(settings.config_dirs());
                attempt.recheck_reply(room, &settings, &instance, task, id)?;
                let adapter = agent.adapter(attempt.config.clone());
                let result = adapter.call(room, task);
                let retry_safe = result
                    .as_ref()
                    .is_err_and(|error| error.is::<LimitReached>())
                    || jobs::fallback_allowed();
                (result, retry_safe)
            }
            Err(error) => (Err(error), true),
        };
        let turn = match result {
            Ok(turn) => turn,
            Err(error) => {
                let limited = roomia_core::adapter::provider_refusal(&error).is_some();
                let reserved = error.is::<LimitReached>();
                limit_hit |= limited;
                let failure = format!("{name}: {error:#}");
                if limited || (mcp && auto) || background {
                    let outcome = if limited { "limit hit" } else { "failed" };
                    if retry_safe {
                        room.append_minutes(&format!("{name} {outcome}: {first_line}"), &failure)?;
                    } else {
                        let _ = room
                            .append_minutes(&format!("{name} {outcome}: {first_line}"), &failure);
                    }
                }
                if background {
                    jobs::check_cancelled()?;
                }
                if !retry_safe {
                    return Err(error);
                }
                if !reserved {
                    remaining = remaining.saturating_sub(1);
                }
                // Without failover, no retry moves to another account of any service that
                // failed. A refusal by roomia's own cap (`LimitReached`) never reached the
                // provider, so auto may still try another account of it.
                if !policy.account_failover {
                    skip_failed_services(&mut failed, (!reserved).then_some(agent), &mut attempts);
                }
                if attempts.peek().is_none() || !(limited || reserved || remaining > 0) {
                    if !auto {
                        return Err(error);
                    }
                    failures.push(name.to_owned());
                    return Err(error.context(failures.join("\n")));
                }
                Jobs::new(room).note_attempt_stop(id, &error);
                failures.push(failure);
                continue;
            }
        };
        if mcp || background {
            let summary: String = turn.text.chars().take(200).collect();
            room.append_minutes(&format!("{name} did: {first_line}"), &summary)?;
        }
        let mut result = turn.result(agent.name(), &attempt.config);
        if let Some(warning) = attempt.model_warning {
            append_warning(&mut result, warning);
        }
        result["id"] = id.into();
        result["chair"] = chair.into();
        result["label"] = jobs::Status::Done.label(chair).into();
        if limit_hit {
            result["limit_hit"] = true.into();
        }
        return Ok(result);
    }
    anyhow::bail!("no job attempts")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn attempt(agent: Agent, instance: Option<&str>) -> Attempt {
        Attempt {
            reply: None,
            agent,
            config: Config {
                instance: instance.map(str::to_owned),
                ..Config::default()
            },
            account_dir: None,
            limit_only: false,
            model_warning: None,
        }
    }

    #[test]
    fn without_failover_a_retry_never_reaches_another_account_of_a_failed_service() {
        let mut attempts = [
            attempt(Agent::Claude, Some("claude2")),
            attempt(Agent::Codex, None),
            attempt(Agent::Claude, Some("claude3")),
            attempt(Agent::Codex, Some("codex2")),
            attempt(Agent::Agy, None),
        ]
        .into_iter()
        .peekable();
        let mut failed = Vec::new();
        let first = attempts.next().unwrap();
        skip_failed_services(&mut failed, Some(first.agent), &mut attempts);
        let second = attempts.next().unwrap();
        assert_eq!(second.agent, Agent::Codex);
        // The codex fallback fails too: neither claude3 nor codex2 is tried. Before, only the
        // first failed service was remembered and codex2 ran.
        skip_failed_services(&mut failed, Some(second.agent), &mut attempts);
        assert_eq!(
            attempts.next().map(|attempt| attempt.agent),
            Some(Agent::Agy)
        );
        assert_eq!(failed, [Agent::Claude, Agent::Codex]);
    }

    #[test]
    fn a_refusal_by_roomias_cap_may_move_to_another_account_but_not_back() {
        let mut attempts = [
            attempt(Agent::Codex, None),
            attempt(Agent::Claude, None),
            attempt(Agent::Claude, Some("claude2")),
            attempt(Agent::Codex, Some("codex2")),
        ]
        .into_iter()
        .peekable();
        let mut failed = Vec::new();
        // codex fails at the provider; claude is then refused by roomia's own cap.
        attempts.next();
        skip_failed_services(&mut failed, Some(Agent::Codex), &mut attempts);
        attempts.next();
        skip_failed_services(&mut failed, None, &mut attempts);
        let next = attempts.next().unwrap();
        assert_eq!(next.instance_name(), "claude2");
        // claude2 fails too: codex2 is still a retry on a failed service.
        skip_failed_services(&mut failed, Some(Agent::Claude), &mut attempts);
        assert!(attempts.next().is_none());
    }

    #[test]
    fn auto_calls_read_every_local_quota_before_they_start() {
        for agent in [
            Agent::Claude,
            Agent::Codex,
            Agent::Agy,
            Agent::Cursor,
            Agent::Devin,
        ] {
            assert!(reads_quota_ahead(agent), "{agent:?}");
        }
        assert!(!reads_quota_ahead(Agent::Copilot));
        assert!(!reads_quota_ahead(Agent::Opencode));
    }

    /// #338: a reading that went stale while the job was queued is refreshed before the cap
    /// applies, and a failed refresh still refuses.
    #[cfg(unix)]
    #[test]
    fn a_queued_job_refreshes_a_stale_reading_before_the_cap() {
        crate::with_test_home(
            "calls::runner::tests::a_queued_job_refreshes_a_stale_reading_before_the_cap",
            |home| {
                use std::os::unix::fs::PermissionsExt;

                let config_root = home.join(".config/roomia");
                fs::create_dir_all(&config_root).unwrap();
                fs::write(
                    config_root.join("budgets.toml"),
                    "[codex]\nweekly_cap = 100\n",
                )
                .unwrap();
                let room = Room::init(home.join("room")).unwrap();
                let settings = Settings::load(room.path()).unwrap();
                let instance = Instance::resolve(&room, &settings, "codex").unwrap();
                let mut config = Config::default();
                instance.configure(&mut config);
                let reset = (Utc::now() + chrono::TimeDelta::days(2)).timestamp();
                roomia_core::quota::cache_codex_rates(
                    home,
                    None,
                    &json!({"secondary": {"used_percent": 20, "resets_at": reset}}),
                    Utc::now() - chrono::TimeDelta::minutes(45),
                )
                .unwrap();
                // The fixture's PATH is the test home.
                let codex = |script: String| {
                    let path = home.join("codex");
                    fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
                    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
                };
                let check = || dispatch_quota(&room, &settings, &instance, &config, true, false);

                codex("exit 1".into());
                let error = check().unwrap_err().to_string();
                assert!(
                    error.contains("cannot verify cap 100") && error.contains("is stale"),
                    "{error}"
                );

                let reply = json!({"id": 2, "result": {"rateLimits": {
                    "secondary": {"usedPercent": 30, "resetsAt": reset},
                }}});
                codex(format!(
                    "read -r a; read -r b; read -r c\nprintf '%s\\n' '{reply}'"
                ));
                check().unwrap();
            },
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_queued_reply_cannot_use_a_reason_in_place_of_a_new_approval() {
        crate::with_test_home(
            "calls::runner::tests::a_queued_reply_cannot_use_a_reason_in_place_of_a_new_approval",
            |home| {
                let room = Room::init(home.join("room")).unwrap();
                let settings = Settings::load(room.path()).unwrap();
                let instance = Instance::resolve(&room, &settings, "codex").unwrap();
                let config = Config {
                    role: Some("junior".into()),
                    timeout: Duration::from_secs(7200),
                    read_only: true,
                    ..Config::default()
                };
                let submission = Submission {
                    access: Some(roomia_core::access::JobAccess {
                        read: vec![".".into()],
                        ..Default::default()
                    }),
                    above_default_reasons: BTreeMap::from([("caps".into(), "Long review".into())]),
                    ..Submission::default()
                };
                let jobs = Jobs::new(&room);
                let result = jobs
                    .run_sync_with(
                        "codex",
                        &config,
                        "Review",
                        |id| Ok(json!({"id": id, "text": "Done", "session_id": "session-1"})),
                        Value::clone,
                        submission,
                    )
                    .unwrap();
                let id = result["id"].as_str().unwrap();
                let mut target = ReplyTarget {
                    session: "session-1".into(),
                    explicit_timeout: true,
                    ..ReplyTarget::default()
                };
                let check = |target: &ReplyTarget| {
                    recheck_reply_policy(&room, &instance, &config, target, "Review", id)
                };
                let error = check(&target).unwrap_err();
                assert!(
                    error.to_string().contains("caps now needs approval"),
                    "{error:#}"
                );
                target.caps_card = true;
                check(&target).unwrap();
            },
        );
    }

    /// A recorded conversation turn meets the settings and quota there are when it runs, not
    /// those the conversation opened with.
    #[cfg(unix)]
    #[test]
    fn a_conversation_turn_gets_the_checks_of_a_fresh_call() {
        crate::with_test_home(
            "calls::runner::tests::a_conversation_turn_gets_the_checks_of_a_fresh_call",
            |home| {
                let config_root = home.join(".config/roomia");
                fs::create_dir_all(&config_root).unwrap();
                fs::write(
                    config_root.join("budgets.toml"),
                    "[codex]\nweekly_cap = 50\n",
                )
                .unwrap();
                fs::write(
                    config_root.join("settings.json"),
                    json!({"model_permissions": {"accounts": {"codex": {
                        "models": {"held-model": "blocked"},
                    }}}})
                    .to_string(),
                )
                .unwrap();
                let room = Room::init(home.join("room")).unwrap();
                roomia_core::trust::set(&room.workspace(), true).unwrap();
                let conversations = |on: bool| {
                    fs::write(
                        room.path().join("routing.toml"),
                        format!("[codex]\nconversation = {on}\n"),
                    )
                    .unwrap();
                };
                let used = |percent: u32| {
                    let reset = (Utc::now() + chrono::TimeDelta::days(2)).timestamp();
                    roomia_core::quota::cache_codex_rates(
                        home,
                        None,
                        &json!({"secondary": {"used_percent": percent, "resets_at": reset}}),
                        Utc::now(),
                    )
                    .unwrap();
                };
                let check = |model: Option<&str>| {
                    let settings = Settings::load(room.path()).unwrap();
                    let instance = Instance::resolve(&room, &settings, "codex").unwrap();
                    let mut config = Config {
                        role: Some("intern".into()),
                        model: model.map(str::to_owned),
                        read_only: true,
                        ..Config::default()
                    };
                    instance.configure(&mut config);
                    check_conversation_turn(&room, "absent", &instance, &mut config, "Go on", true)
                };

                conversations(true);
                used(20);
                check(None).unwrap();

                let error = check(Some("held-model")).unwrap_err().to_string();
                assert!(error.contains("held-model is blocked"), "{error}");

                used(60);
                let error = check(None).unwrap_err();
                assert!(error.is::<LimitReached>(), "{error:#}");
                assert!(error.to_string().contains("quota cap"), "{error:#}");

                used(20);
                conversations(false);
                let error = check(None).unwrap_err().to_string();
                assert!(error.contains("does not allow conversations"), "{error}");
            },
        );
    }

    /// #353: dispatch_quota refreshes only on paths that check the reading, so a CLI auto call
    /// does not trigger a paid Claude quota refresh.
    #[cfg(unix)]
    #[test]
    fn dispatch_quota_skips_refresh_when_no_cap_is_checked() {
        crate::with_test_home(
            "calls::runner::tests::dispatch_quota_skips_refresh_when_no_cap_is_checked",
            |home| {
                use std::os::unix::fs::PermissionsExt;

                let config_root = home.join(".config/roomia");
                fs::create_dir_all(&config_root).unwrap();
                fs::write(
                    config_root.join("budgets.toml"),
                    "[claude]\nweekly_cap = 100\n",
                )
                .unwrap();
                let room = Room::init(home.join("room")).unwrap();
                let settings = Settings::load(room.path()).unwrap();
                let instance = Instance::resolve(&room, &settings, "claude").unwrap();
                let mut config = Config::default();
                instance.configure(&mut config);
                let marker = home.join("claude-called");
                let claude = home.join("claude");
                fs::write(
                    &claude,
                    "#!/bin/sh\nprintf called > \"$HOME/claude-called\"\nexit 1\n",
                )
                .unwrap();
                fs::set_permissions(&claude, fs::Permissions::from_mode(0o755)).unwrap();

                dispatch_quota(&room, &settings, &instance, &config, false, true).unwrap();
                assert!(!marker.exists(), "CLI auto call triggered a quota refresh");

                let error = dispatch_quota(&room, &settings, &instance, &config, true, true)
                    .unwrap_err()
                    .to_string();
                assert!(error.contains("cannot verify cap 100"), "{error}");
                assert!(marker.exists(), "MCP auto call did not trigger refresh");
            },
        );
    }

    #[test]
    fn the_busy_note_looks_for_the_instance_not_the_adapter() {
        assert_eq!(
            attempt(Agent::Claude, Some("claude2")).instance_name(),
            "claude2"
        );
        assert_eq!(attempt(Agent::Claude, None).instance_name(), "claude");
    }
}
