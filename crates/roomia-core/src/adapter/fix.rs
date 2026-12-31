use super::{
    CallTimeout, Config, MeasuredUsage, SessionRun, StoppedRun, Turn, Usage, call_lock, call_role,
    explain_timeout, mark_interrupted, provider_refusal, seal_turn, watch_share, worker_read_only,
};
use crate::activity;
use crate::call_policy::Continue;
use crate::jobs;
use crate::jobs::Jobs;
use crate::roles;
use crate::roles::Audit;
use crate::roles::Resolved;
use crate::room::CostEntry;
use crate::room::Room;
use crate::route::Settings;
use crate::vault::Vault;
use crate::worker_folders;
use crate::workspace::Access;
use crate::workspace::Worktree;
use anyhow::Context;
use anyhow::Result;
use anyhow::bail;
use chrono::Utc;
use std::borrow::Cow;
use std::path::Path;
use std::time::Instant;

/// What a fix round needs of the job whose tests failed in the merge queue.
struct FixCall<'a> {
    adapter: &'a str,
    agent: &'a str,
    room: &'a Room,
    run_room: &'a Room,
    config: &'a Config,
    role: &'a Resolved,
    jobs: &'a Jobs,
    job: &'a str,
    worktree: &'a Worktree,
    /// The checkout before the agent's first round, for the job's total changes.
    started: &'a crate::workspace_diff::WorkspaceDiff,
    vault: &'a Vault,
    marker: &'a Path,
    /// Starts the quota share watch for one fix round, as for the first round.
    watch: &'a dyn Fn() -> Option<crate::share_watch::Guard>,
}

/// The adapter call of [`fix_failed_merge`]: resumes the job's session with `prompt` alone,
/// without the text, the vault notes and the quota check of a new call, then seals the checkout
/// and saves the job's result. An account that took the job over (`Continue::Latest(false)`)
/// starts a session of its own.
pub(super) fn fix_call(
    adapter: &str,
    room: &Room,
    config: &Config,
    prompt: &str,
    run: &mut impl FnMut(&Room, &Config, &Resolved, &mut SessionRun, &str) -> Result<Turn>,
    job: &str,
) -> Result<Turn> {
    let jobs = Jobs::new(room);
    let worktree = Worktree::load(room, job)?;
    let settings = Settings::load(room.path())?;
    let mut role = call_role(room, adapter, config)?;
    let mut config = config.clone();
    if !role.trusted {
        if let Some(dir) = &config.config_dir {
            crate::instances::require_account_dir(adapter, config.account_name(adapter), dir)?;
        }
        config.args.clear();
    }
    config.apply_role(adapter, &role.name, &role.capabilities)?;
    worker_folders::bind(&mut config, adapter, role.role, room, role.trusted)?;
    worker_folders::prepare(&mut config, adapter, &worktree.path, role.trusted)?;
    let agent = config.agent(adapter);
    // Shared: the fix rounds of other jobs resume other sessions and run side by side, while a
    // call that continues a stored session of this agent could pick this one.
    let _session_lock = call_lock(room, &format!(".{agent}.session.lock"), Access::Shared)?;
    let costs = room.costs()?;
    let fresh = config.sessions.continuation == Continue::Latest(false);
    let session = (!fresh)
        .then(|| jobs.session_job_with_costs(job, Some(agent), &costs))
        .transpose()?
        .map(|saved| saved.session);
    let totals = session.as_deref().and_then(|session| {
        costs
            .iter()
            .rev()
            .filter(|entry| config.cost_agent(adapter, entry) && entry.session == session)
            .find_map(|entry| {
                entry
                    .session_totals
                    .or_else(|| entry.job.is_none().then(|| entry.usage()))
            })
    });
    let mut prompt = Cow::Borrowed(prompt);
    // A resumed session has the role instructions already.
    if fresh && let Some(text) = worker_folders::prompt_text(adapter, &config)? {
        prompt.to_mut().push_str(&format!("\n\n{text}"));
    }
    role.protection.use_worktree(&worktree);
    let read_only = worker_read_only(adapter, room, &config, &role)?;
    role.protection.keep_read_only(read_only);
    let run_room = room.in_worktree(&worktree.path);
    let vault = Vault::at(room.path(), &room.workspace()).fenced(room.fence());
    let call = FixCall {
        adapter,
        agent,
        room,
        run_room: &run_room,
        config: &config,
        role: &role,
        jobs: &jobs,
        job,
        worktree: &worktree,
        started: &worktree.started(),
        vault: &vault,
        marker: &room.path().join(format!(".{agent}.interrupted")),
        watch: &|| watch_share(adapter, room, &config, &settings, None, Utc::now()),
    };
    let before = jobs.saved_usage(job)?;
    let started = Instant::now();
    let mut invoke = || fix_round(&call, run, session.as_deref(), totals, &prompt);
    #[cfg(unix)]
    let result = if jobs.batch_repair(job).is_some() {
        let lock = jobs
            .try_batch_repair_lock(job)?
            .context("the earlier repair is still running")?;
        super::follow_up::BATCH_FIX_LOCK.set(Some(lock));
        let result = invoke();
        super::follow_up::BATCH_FIX_LOCK.set(None);
        result
    } else {
        invoke()
    };
    #[cfg(not(unix))]
    let result = invoke();
    let turn = result.map_err(|error| {
        // A fix round past the hard token cap stops the job like the first round.
        let Some(round) = error
            .downcast_ref::<roles::HardCapReached>()
            .map(|cap| cap.tokens)
        else {
            return error;
        };
        StoppedRun {
            room,
            jobs: &jobs,
            job,
            worktree: Some(&worktree),
            account: config.account_name(adapter),
            tokens: roles::weighted_tokens(before).saturating_add(round),
            seconds: started.elapsed().as_secs_f64(),
        }
        .stop(error, true, None)
    })?;
    let head = seal_turn(room, &jobs, job, &vault, &worktree, &turn)?;
    jobs.save_fix_result(job, head, turn.result(adapter, &config))?;
    Ok(turn)
}

/// One fix round: resumes the agent's session in its checkout with `prompt`, or starts one
/// without a `session_id`, audited and logged like a call of its own.
fn fix_round(
    call: &FixCall<'_>,
    run: &mut impl FnMut(&Room, &Config, &Resolved, &mut SessionRun, &str) -> Result<Turn>,
    session_id: Option<&str>,
    totals: Option<Usage>,
    prompt: &str,
) -> Result<Turn> {
    if jobs::cancellable() {
        jobs::check_cancelled()?;
    }
    let role = call.role;
    let audit = Audit::capture(role)?;
    let snapshot = call.worktree.snapshot()?;
    let mut session = SessionRun {
        resume: session_id.map(str::to_owned),
        save_to: Some((Jobs::new(call.room), call.job.to_owned())),
        ..SessionRun::default()
    };
    jobs::update_cli(|cli| *cli = Default::default());
    let started = Instant::now();
    let mut result = {
        let _watch = activity::watch_room(call.run_room);
        let _share = (call.watch)();
        role.protection.clear_room_read_only();
        run(call.run_room, call.config, role, &mut session, prompt)
            .map_err(|error| explain_timeout(call.agent, error))
    };
    let seconds = started.elapsed().as_secs_f64();
    let cancelled = if jobs::cancellable() {
        jobs::check_cancelled()
    } else {
        Ok(())
    };
    let round = call.worktree.report(&snapshot)?;
    let total = call.worktree.report(call.started)?;
    call.jobs
        .record_vault_changes(call.job, call.vault, &call.run_room.workspace(), &total)?;
    let violation = audit.violation(&Audit::capture(role)?, role, &round);
    if let Ok(turn) = &mut result {
        turn.seconds = seconds;
        if let Some(now) = turn.session_totals {
            if let Some(measured) = session.measured.filter(|sample| sample.totals == Some(now)) {
                turn.usage = measured.usage;
            } else if let Some(before) = totals {
                turn.usage = now.since(before);
            }
        }
    }
    let measurement = match &result {
        Ok(turn) => Some(MeasuredUsage {
            usage: turn.usage,
            totals: turn.session_totals,
            metrics: turn.metrics,
        }),
        Err(_) => session.measured,
    };
    // Past the hard token cap the round ends the job as a stop at a limit (C13), saved by the
    // caller; it is no violation.
    let hard_cap = measurement
        .as_ref()
        .and_then(|measurement| role.check_usage(measurement.usage).err());
    let id = result
        .as_ref()
        .ok()
        .map(|turn| turn.session_id.clone())
        .or_else(|| session.observed.clone())
        .or_else(|| session_id.map(str::to_owned));
    call.jobs.record_call(
        call.job,
        id.as_deref(),
        total.changes,
        total.warning.or_else(|| Some(call.worktree.recovery())),
        violation.clone(),
    )?;
    if let Some(id) = &id
        && (cancelled.is_err()
            || hard_cap.is_some()
            || result.as_ref().is_err_and(|error| {
                error.is::<CallTimeout>()
                    || error.is::<crate::share_watch::ShareReached>()
                    || provider_refusal(error).is_some()
                    || error.is::<roles::HardCapReached>()
            }))
    {
        mark_interrupted(call.room, call.marker, id, true)?;
    }
    if let Some(id) = &id
        && (result.is_ok() || session.observed.is_some())
    {
        call.room.set_session(call.agent, id)?;
    }
    if let Some(measurement) = measurement {
        call.room.log_cost(CostEntry {
            time: Utc::now(),
            agent: call.agent.into(),
            account: call.config.account.clone(),
            role: Some(role.name.clone()),
            model: call.config.effective_model(call.adapter),
            effort: call.config.effort,
            note: Some("check fix round".into()),
            input_tokens: measurement.usage.input_tokens,
            cached_tokens: measurement.usage.cached_tokens,
            output_tokens: measurement.usage.output_tokens,
            seconds,
            session: id.unwrap_or_default(),
            job: Some(call.job.to_owned()),
            metrics: measurement.metrics,
            session_totals: measurement.totals,
        })?;
    }
    if let Some(violation) = violation {
        bail!("{violation}");
    }
    cancelled?;
    if let Some(cap) = hard_cap {
        return Err(cap.into());
    }
    let turn = result.context("the check fix round failed")?;
    call.jobs.save_reply(call.job, &turn.text)?;
    record_shell(call.jobs, call.job, &turn);
    if let Some(error) = session.bookkeeping_error {
        return Err(error);
    }
    jobs::take_log_error()?;
    Ok(turn)
}

/// Keeps the turn's shell commands outside the job's `expected_shell` on the job (#247). Record
/// only: a failure to write is dropped and never stops the job.
pub(crate) fn record_shell(jobs: &Jobs, job: &str, turn: &Turn) {
    if let Some(commands) = &turn.shell_commands {
        let _ = jobs.record_shell_commands(job, commands);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(target_os = "linux")]
    use crate::adapter::read_interrupted;
    use crate::adapter::test_support::*;
    #[cfg(target_os = "linux")]
    use std::env;
    #[cfg(target_os = "linux")]
    use std::fs;
    #[cfg(target_os = "linux")]
    use std::process::Command;

    #[test]
    fn fix_round_starts_the_quota_share_watch_before_the_agent_runs() -> Result<()> {
        let temp = tempfile::tempdir()?;
        init_git_repo(temp.path())?;
        let room = Room::init(temp.path())?;
        let config = Config::default();
        let role_policy = crate::roles::Policy::load(&room)?;
        let role =
            role_policy.resolve(&room, "codex", "codex", &Default::default(), None, false)?;
        let jobs = Jobs::new(&room);
        let job_record = jobs.start(&room, "codex", &config, "fix", serde_json::json!({}))?;
        let job_id = job_record["id"].as_str().expect("job id");
        let worktree = Worktree::create(&room, job_id)?;
        let run_room = room.in_worktree(&worktree.path);
        let started = worktree.started();
        let vault = Vault::at(room.path(), &room.workspace());
        let marker = room.path().join(".codex.interrupted");
        let watches = std::cell::Cell::new(0);
        let call = FixCall {
            adapter: "codex",
            agent: "codex",
            room: &room,
            run_room: &run_room,
            config: &config,
            role: &role,
            jobs: &jobs,
            job: job_id,
            worktree: &worktree,
            started: &started,
            vault: &vault,
            marker: &marker,
            watch: &|| {
                watches.set(watches.get() + 1);
                None
            },
        };
        let mut watched_when_run = 0;
        let _ = fix_round(
            &call,
            &mut |_room, _config, _role, _session, _prompt| {
                watched_when_run = watches.get();
                bail!("stop here");
            },
            Some("sess-fix-2"),
            None,
            "fix it",
        );
        assert_eq!(
            watched_when_run, 1,
            "the watch starts before the round runs"
        );
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn fix_round_marks_session_interrupted_when_cancelled_mid_round() -> Result<()> {
        const CHILD: &str = "ROOMIA_FIX_ROUND_CANCEL_TEST_CHILD";
        if env::var_os(CHILD).is_none() {
            let output = Command::new(env::current_exe()?)
                .args([
                    "--exact",
                    "adapter::fix::tests::fix_round_marks_session_interrupted_when_cancelled_mid_round",
                ])
                .env(CHILD, "1")
                .output()?;
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                output.status.success() && stdout.contains("1 passed"),
                "stdout: {stdout}\nstderr: {stderr}"
            );
            return Ok(());
        }

        let temp = tempfile::tempdir()?;
        init_git_repo(temp.path())?;
        let room = Room::init(temp.path())?;
        let config = Config::default();
        let role_policy = crate::roles::Policy::load(&room)?;
        let role =
            role_policy.resolve(&room, "codex", "codex", &Default::default(), None, false)?;
        let jobs = Jobs::new(&room);
        let job_record = jobs.start(&room, "codex", &config, "fix", serde_json::json!({}))?;
        let job_id = job_record["id"].as_str().expect("job id");
        let worktree = Worktree::create(&room, job_id)?;
        let run_room = room.in_worktree(&worktree.path);
        let started = worktree.started();
        let vault = Vault::at(room.path(), &room.workspace());
        let marker = room.path().join(".codex.interrupted");
        let call = FixCall {
            adapter: "codex",
            agent: "codex",
            room: &room,
            run_room: &run_room,
            config: &config,
            role: &role,
            jobs: &jobs,
            job: job_id,
            worktree: &worktree,
            started: &started,
            vault: &vault,
            marker: &marker,
            watch: &|| None,
        };
        let log_file = fs::File::create(temp.path().join("fix.log"))?;
        let outcome = jobs::with_test_output(job_id, log_file, true, || {
            fix_round(
                &call,
                &mut |_room, _config, _role, _session, _prompt| {
                    crate::platform::linux::set_worker_stop(true);
                    bail!("job cancelled");
                },
                Some("sess-fix-1"),
                None,
                "fix it",
            )
        });
        assert!(outcome.is_err());
        assert!(
            read_interrupted(&marker)?.contains("sess-fix-1"),
            "cancelled fix round must mark session interrupted"
        );
        Ok(())
    }
}
