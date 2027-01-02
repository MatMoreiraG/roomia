use crate::activity;
use crate::call_policy::Continue;
use crate::call_policy::Notes;
use crate::call_policy::OnMaxContext;
use crate::call_policy::RoomPolicy;
use crate::jobs;
use crate::jobs::Jobs;
use crate::merge_queue;
use crate::merge_queue::PendingMerge;
use crate::merge_queue::Settled;
use crate::quota;
use crate::quota::Budgets;
use crate::quota::Quota;
use crate::roles;
use crate::roles::Audit;
use crate::roles::Resolved;
use crate::room::CostEntry;
use crate::room::Room;
use crate::route::Settings;
use crate::vault::Vault;
use crate::worker_folders;
use crate::workspace;
use crate::workspace::Access;
use crate::workspace::Workspace;
use crate::workspace::Worktree;
use anyhow::Context;
use anyhow::Result;
use anyhow::bail;
use chrono::DateTime;
use chrono::Utc;
use std::fs;
use std::fs::OpenOptions;
use std::path::Path;
use std::path::PathBuf;
use std::process;
use std::process::Command;
use std::process::Stdio;
use std::time::Instant;
use std::time::SystemTime;

mod checkout;
mod config;
mod environment;
mod fix;
mod follow_up;
mod prompt;
mod sandbox_command;
mod session;
mod subprocess;
#[cfg(test)]
mod test_support;
#[cfg(test)]
mod tests;
mod turns;

use checkout::{StoppedRun, seal_turn};
pub use config::{Config, SecretEnv};
pub(crate) use environment::{ROOMIA_VARS, adapter_env_allow, restrict_env, restrict_for};
use environment::{env_allowed, passed_value, primary_env};
use fix::fix_call;
pub(crate) use fix::record_shell;
use follow_up::call_role;
#[cfg(all(test, unix))]
pub(crate) use follow_up::resolve_merge_conflict_with;
#[cfg(test)]
pub(crate) use follow_up::run_conversation_turn_with;
use follow_up::{CONFLICT_CHECKOUT, MERGE_FIX, REVIEW_REVISION};
pub(crate) use follow_up::{
    NoAccount, TurnRefused, call_reviewer_with, cannot_fix, fix_failed_merge,
    resolve_merge_conflict,
};
pub use follow_up::{
    conversation_turn, hand_off_send_back, hand_off_send_back_by, run_conversation_turn,
    run_handed_off_send_back, send_back_for_review, start_conversation_turn,
};
use prompt::{
    JOB_FACTS, capabilities_footer, gate_commands_block, prepend_prompt_part, record_prompt_append,
    report_form, workspace_prompt,
};
pub use sandbox_command::provider_refusal;
pub(crate) use sandbox_command::{
    add_draft_dir, command, role_command, role_command_with, sandbox_required, worker_read_only,
};
use sandbox_command::{check_routing_args, explain_timeout, require_sandbox};
pub use session::{
    MaxContextFresh, fresh_session_warning, max_context_fresh_warning, max_context_refusal,
};
pub(crate) use session::{MeasuredUsage, SessionRun, check_max_context};
use session::{
    can_compact, login_changed, mark_interrupted, read_interrupted, resolve_resume_session,
};
use subprocess::STOP_HOOK_GRACE;
pub use subprocess::{CallTimeout, Output, capture};
pub(crate) use subprocess::{
    ProcessLimits, RESULT_EXIT_GRACE, StreamLine, capture_model_catalog, login_check_command,
    missing_program_error, probe_directory, quiet_exit_code, spawn, spawn_checked,
    spawn_checked_observed, spawn_checked_stderr, spawn_until_final, watch_model_catalog,
};
pub use turns::{CallMetrics, Effort, Turn, Usage};
pub(crate) use turns::{TurnReport, json_lines, merge_warning, tokens, turn};

// Keep the legacy worktree wrapper available in normal builds until it is retired.
const _: fn(&Worktree, &Room, &str) -> Result<Option<String>> = Worktree::finish;

pub trait Adapter {
    fn name(&self) -> &str;
    fn call(&self, room: &Room, prompt: &str) -> Result<Turn>;
    fn interactive_cmd(&self, room: &Room) -> Option<Command>;
    fn quota(&self, room: &Room) -> Quota;
}

/// Whether a call of `adapter` with `config` would write nothing in the room checkout: it only
/// reads, or it works in its own checkout. The scheduler makes no such jobs wait for each other on
/// declared files (#350). The same test as [`run_call`]'s, taken before the job starts.
pub(crate) fn stays_out_of_room_checkout(
    room: &Room,
    adapter: &str,
    config: &Config,
) -> Result<bool> {
    let policy = RoomPolicy::load(room.path())?;
    let mut role = Settings::load(room.path())?.resolve_adapter_role(
        room,
        &roles::Policy::load(room)?,
        config.agent(adapter),
        adapter,
        config.role.as_deref(),
        config.role_approved,
    )?;
    config.restrict_role(adapter, &mut role)?;
    let scope = role.capabilities.scope();
    if scope == roles::EditScope::ReadOnly
        && !role.capabilities.can.contains(&roles::Action::Commit)
    {
        return Ok(true);
    }
    Ok(scope != roles::EditScope::Deliverables
        && config.worktree.unwrap_or(policy.worktrees())
        && worktree_unavailable(room)?.is_none())
}

/// Why no job of `room` can get its own checkout, as its workspace is now; `None` if it can.
/// Whether the room turns worktrees off is [`RoomPolicy`]'s to say. Runs Git, so not for a UI
/// thread.
pub fn isolated_checkout_unavailable(room: &Room) -> Result<Option<&'static str>> {
    worktree_unavailable(room)
}

/// Checks the input checkout before creating a private clone. Setup errors after these
/// checks still fail the call, since they are not a reason to switch to the shared checkout.
fn worktree_unavailable(room: &Room) -> Result<Option<&'static str>> {
    let project = roomia_platform::fs::canonicalize(room.workspace())?;
    let git = |args: &[&str]| -> Result<_> {
        #[cfg(test)]
        let mut command = crate::test_git(&project);
        #[cfg(not(test))]
        let mut command = roomia_platform::programs::git();
        command
            .current_dir(&project)
            .stdin(Stdio::null())
            .env("LC_ALL", "C")
            .env("GIT_NO_LAZY_FETCH", "1")
            .env("GIT_OPTIONAL_LOCKS", "0")
            .args(["-c", "core.fsmonitor=false"]);
        for key in [
            "GIT_DIR",
            "GIT_WORK_TREE",
            "GIT_COMMON_DIR",
            "GIT_INDEX_FILE",
            "GIT_NAMESPACE",
            "GIT_OBJECT_DIRECTORY",
            "GIT_ALTERNATE_OBJECT_DIRECTORIES",
            "GIT_CONFIG_COUNT",
            "GIT_CONFIG_PARAMETERS",
        ] {
            command.env_remove(key);
        }
        command.args(args).output().context("could not run git")
    };
    let checked = |output: process::Output, operation: &str| -> Result<Vec<u8>> {
        anyhow::ensure!(
            output.status.success(),
            "git {operation} failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
        Ok(output.stdout)
    };
    let root = match git(&["rev-parse", "--show-toplevel"]) {
        Err(error)
            if error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound) =>
        {
            return Ok(Some("Git is not installed"));
        }
        root => root?,
    };
    let error = String::from_utf8_lossy(&root.stderr);
    if !root.status.success()
        && (error.contains("not a git repository") || error.contains("must be run in a work tree"))
    {
        return Ok(Some("workspace is not a Git checkout root"));
    }
    let root = checked(root, "rev-parse --show-toplevel")?;
    if roomia_platform::fs::canonicalize(Path::new(
        std::str::from_utf8(&root)?.trim_end_matches('\n'),
    ))? != project
    {
        return Ok(Some("workspace is not a Git checkout root"));
    }
    let branch = git(&["symbolic-ref", "--quiet", "HEAD"])?;
    if branch.status.code() == Some(1) {
        return Ok(Some(
            "HEAD is detached; worktree mode needs a checked-out branch",
        ));
    }
    checked(branch, "symbolic-ref HEAD")?;
    let head = git(&["rev-parse", "--verify", "--quiet", "HEAD^{commit}"])?;
    if head.status.code() == Some(1) {
        return Ok(Some("the checked-out branch has no commit"));
    }
    let head = checked(head, "rev-parse HEAD")?;
    let head = std::str::from_utf8(&head)?.trim_end_matches('\n');

    let entries = checked(
        git(&["ls-tree", "-r", "-z", "--full-tree", head])?,
        "ls-tree",
    )?;
    let room_relative = room
        .path()
        .strip_prefix(&project)
        .ok()
        .filter(|p| !p.as_os_str().is_empty());
    if let Some(relative) = room_relative {
        let relative = relative
            .to_str()
            .context("room path must be UTF-8 for worktree mode")?;
        let staged = checked(
            git(&["--literal-pathspecs", "ls-files", "-z", "--", relative])?,
            "ls-files",
        )?;
        if !staged.is_empty() {
            return Ok(Some("the room directory is tracked in Git"));
        }
    }
    for entry in entries.split(|byte| *byte == 0) {
        let Some(tab) = entry.iter().position(|byte| *byte == b'\t') else {
            continue;
        };
        let path = roomia_platform::fs::path_from_bytes(&entry[tab + 1..]);
        if room_relative.is_some_and(|relative| path.starts_with(relative)) {
            return Ok(Some("the room directory is tracked in Git"));
        }
        if entry.starts_with(b"160000 ")
            || path.file_name().is_some_and(|name| name == ".gitmodules")
        {
            return Ok(Some("the Git checkout uses submodules"));
        }
    }
    if project.join(".gitmodules").try_exists()? {
        return Ok(Some("the Git checkout uses submodules"));
    }

    let lfs = git(&[
        "grep",
        "--quiet",
        "--no-textconv",
        "-E",
        "-e",
        r"^[[:space:]]*[^#[:space:]][^[:space:]]*[[:space:]]+([^[:space:]]+[[:space:]]+)*filter=lfs([[:space:]]|$)",
        head,
        "--",
        ":(glob)**/.gitattributes",
    ])?;
    if lfs.status.code() == Some(1) {
        return Ok(None);
    }
    checked(lfs, "grep for Git LFS attributes")?;
    Ok(Some("the Git checkout uses Git LFS"))
}

#[derive(Debug)]
pub(crate) struct WorktreeSealFailed;

impl std::fmt::Display for WorktreeSealFailed {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("could not seal the job worktree")
    }
}

pub(crate) fn call(
    adapter: &str,
    room: &Room,
    config: &Config,
    prompt: &str,
    mut run: impl FnMut(&Room, &Config, &Resolved, &mut SessionRun, &str) -> Result<Turn>,
) -> Result<Turn> {
    if let Some(job) = MERGE_FIX.take() {
        return fix_call(adapter, room, config, prompt, &mut run, &job);
    }
    let mut worktree = None;
    let result = run_call(adapter, room, config, prompt, run, &mut worktree);
    let (mut turn, head) = match &worktree {
        // A job stopped at a limit was saved (C13): its text carries the ask, and the recovery
        // steps stay with `roomia job ID --recover`.
        Some(worktree) if result.is_err() && Jobs::new(room).stopped_at_limit(worktree.id()) => {
            result?
        }
        Some(worktree) => result.with_context(|| worktree.after_failure())?,
        None => result?,
    };
    if let Some((worktree, head)) = worktree.zip(head) {
        let jobs = Jobs::new(room);
        let id = worktree.id().to_owned();
        if jobs::cancellable() {
            jobs::check_cancelled().with_context(|| worktree.recovery())?;
        }
        jobs.enter_merge(&id).with_context(|| worktree.recovery())?;
        let pending = PendingMerge::new(worktree, head);
        let settled = match crate::vault::declared_unfinished(&turn.text) {
            Some(left) => Settled::new(merge_queue::park_unfinished(
                room, &jobs, &id, &pending, &left,
            )),
            None => merge_queue::process_and_fix(room, &jobs, &id, pending)?,
        };
        if let Some(fixed) = settled.turn {
            turn = turn.followed_by(fixed);
        }
        turn.check = settled.check;
        let outcome = settled.outcome;
        let landed = outcome.state.landed();
        let waiting_for_review = outcome.state == merge_queue::MergeState::WaitingForReview;
        turn.worktree_merge_blocked = !landed && !waiting_for_review;
        turn.warning = Some(TurnReport {
            warning: merge_warning(&outcome),
            merge: Some(outcome.to_value()),
        });
        if !waiting_for_review {
            jobs.finish_merge(&id, landed, outcome.reason)?;
        }
    }
    Ok(turn)
}

/// A call past an ask level starts only after the user approved it in the app; the leader's call
/// asked before the job existed. Anything else at the ask level (backlog, scheduled or queued
/// work, a fallback account) has no one waiting to approve it, so it is not started.
fn unattended_ask(quota: &Quota, ask: Option<quota::AskCrossing>, approved: bool) -> Result<()> {
    match ask {
        Some(ask) if !approved => Err(quota::LimitReached(crate::call_approval::unattended(
            &quota.agent,
            &ask.details,
        ))
        .into()),
        _ => Ok(()),
    }
}

fn call_lock(room: &Room, name: &str, access: Access) -> Result<crate::state::UnlockOnDrop> {
    let lock = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(room.path().join(name))?;
    workspace::acquire(&lock, access)?;
    Ok(crate::state::UnlockOnDrop(lock))
}

/// Reads the quota of the call's account.
fn quota_reader(
    adapter: &str,
    room: &Room,
    config: &Config,
) -> impl Fn(DateTime<Utc>) -> Quota + use<> {
    let (adapter, home, room, dir, model) = (
        adapter.to_owned(),
        config.home.clone(),
        room.path().to_owned(),
        config.config_dir.clone(),
        config.effective_model(adapter),
    );
    let account = config.account_name(&adapter).to_owned();
    move |now| {
        let mut quota = match adapter.as_str() {
            "claude" => quota::read_claude_account(&home, &room, dir.as_deref(), now),
            "codex" => quota::read_codex_account(&home, dir.as_deref(), now),
            "agy" => quota::read_agy(&home, &room, now).for_model(model.as_deref()),
            _ => unreachable!("unsupported quota limits"),
        };
        quota.agent.clone_from(&account);
        quota
    }
}

/// Starts the watch that stops the call at the quota share of its account. Claude and Codex
/// update their readings during calls; agy can only use externally refreshed ones.
fn watch_share(
    adapter: &str,
    room: &Room,
    config: &Config,
    settings: &Settings,
    baseline: Option<&Quota>,
    checked_at: DateTime<Utc>,
) -> Option<crate::share_watch::Guard> {
    if !matches!(adapter, "claude" | "codex" | "agy") {
        return None;
    }
    let read = quota_reader(adapter, room, config);
    let path = room.path().to_owned();
    let dir = config.config_dir.clone();
    let account = config.account_name(adapter).to_owned();
    let adapter = adapter.to_owned();
    let settings = settings.clone();
    let limits = move || {
        settings.account_limits(
            &path,
            &adapter,
            &account,
            dir.as_deref(),
            &Budgets::load(Some(&path)),
        )
    };
    let first = limits();
    Some(crate::share_watch::start(
        Box::new(move |now| read(now).with_limits(limits())),
        first,
        baseline,
        checked_at,
        Instant::now() + crate::share_watch::INTERVAL,
    ))
}

fn run_call(
    adapter: &str,
    room: &Room,
    config: &Config,
    prompt: &str,
    mut run: impl FnMut(&Room, &Config, &Resolved, &mut SessionRun, &str) -> Result<Turn>,
    worktree: &mut Option<Worktree>,
) -> Result<(Turn, Option<String>)> {
    let jobs = Jobs::new(room);
    let routing = room.ensure_routing_config()?;
    let paths = [room.path().join("room.toml"), routing];
    let revision = || {
        paths
            .iter()
            .map(fs::read)
            .collect::<std::io::Result<Vec<_>>>()
    };
    let configured = revision()?;
    let policy = RoomPolicy::load(room.path())?;
    let role_policy = roles::Policy::load(room)?;
    let settings = Settings::load(room.path())?;
    let agent = config.agent(adapter);
    anyhow::ensure!(
        crate::route::valid_agent_name(agent)
            && settings.adapter(agent).is_none_or(|value| value == adapter),
        "invalid instance {agent} for adapter {adapter}"
    );
    let mut role = settings.resolve_adapter_role(
        room,
        &role_policy,
        agent,
        adapter,
        config.role.as_deref(),
        config.role_approved,
    )?;
    if let Some(reason) = crate::contract::role_refusal(adapter, role.role) {
        bail!("{reason}");
    }
    let mut config = config.clone();
    jobs.inherit_guest_restrictions(&mut config)?;
    if !role_policy.trusted {
        // A queued call may have been configured before trust or account state changed.
        if let Some(dir) = &config.config_dir {
            crate::instances::require_account_dir(adapter, config.account_name(adapter), dir)?;
        }
        config.args.clear();
    }
    config.restrict_role(adapter, &mut role)?;
    config.apply_role(adapter, &role.name, &role.capabilities)?;
    worker_folders::bind(&mut config, adapter, role.role, room, role_policy.trusted)?;
    // A `from_saved` job without saved work is refused before the call waits for a chair:
    // waiting cannot give it saved work, and every chair may be held by finished jobs.
    if let Some(parent) = config.from_saved.as_deref() {
        jobs.saved_start(room, parent)?;
    }
    let Some(job) = jobs::current_id() else {
        return jobs
            .run_sync(
                adapter,
                &config,
                prompt,
                |_| call(adapter, room, &config, prompt, run),
                |turn| turn.result(adapter, &config),
            )
            .map(|turn| (turn, None));
    };
    jobs.attempt(&job, adapter, &config)?;
    let revising = REVIEW_REVISION.with_borrow(|current| current.as_deref() == Some(&job));
    if revising {
        *worktree = Some(Worktree::load(room, &job)?);
    }
    let conflict_checkout = CONFLICT_CHECKOUT
        .with_borrow(Clone::clone)
        .map(|id| Worktree::load(room, &id))
        .transpose()?;
    let resolving = conflict_checkout.is_some();
    // Fresh calls of one agent run side by side and only share the agent lock. A call that
    // continues a stored session holds the session lock for its whole run, so two calls never
    // resume one session, and takes the agent lock alone until it has picked that session, so
    // it never picks one a running call is still writing.
    let continues = config.sessions.continuation != Continue::Latest(false);
    let _session_lock = continues
        .then(|| call_lock(room, &format!(".{agent}.session.lock"), Access::Exclusive))
        .transpose()?;
    let agent_lock = call_lock(
        room,
        &format!(".{agent}.lock"),
        if continues {
            Access::Exclusive
        } else {
            Access::Shared
        },
    )?;
    let capabilities = &role.capabilities;
    // Adapters enforce the resolved scope. Even deliverables-only roles can write to
    // workspace/deliverables, which other writers can also edit.
    let scope = capabilities.scope();
    anyhow::ensure!(
        !resolving || scope == roles::EditScope::Workspace,
        "the {} role cannot edit files in the conflict checkout",
        role.name
    );
    let can_commit = capabilities.can.contains(&roles::Action::Commit);
    let writes_workspace = scope != roles::EditScope::ReadOnly || can_commit;
    // A meeting guest edits only in a checkout of its own, also when a call resumes its job.
    let guest_edit = writes_workspace && (config.meeting_guest || jobs.is_meeting_guest(&job));
    let mut fallback_warning = None;
    // `from_saved` (C13): the checkout starts from another job's saved work, or the call is
    // refused; it never falls back to a clean checkout.
    let saved = config
        .from_saved
        .as_deref()
        .map(|parent| jobs.saved_start(room, parent))
        .transpose()?;
    // Worktrees are on by default. Falling back to the shared checkout (no Git, submodules, a
    // detached HEAD...) is only reported when the call or room.toml asked for a worktree.
    let requested = config.worktree.or(policy.worktrees);
    if !resolving
        && !revising
        && scope != roles::EditScope::Deliverables
        && writes_workspace
        && requested.unwrap_or(policy.worktrees())
    {
        jobs::update_cli(|cli| *cli = Default::default());
        let unavailable = match worktree_unavailable(room)? {
            Some(reason) => Some(reason),
            None => {
                // Only a fresh call starts from the pending work on its files (#350): saved work
                // has its own start, and a continued session starts from the room branch.
                let parents = if saved.is_some() || continues {
                    Vec::new()
                } else {
                    jobs.pin_parents(room, &job).unwrap_or_else(|error| {
                        eprintln!("roomia: could not look for pending work: {error:#}");
                        Vec::new()
                    })
                };
                match Worktree::create_with(room, &job, saved.as_ref(), &parents) {
                    Ok(created) => {
                        let used = created.parents().to_vec();
                        *worktree = Some(created);
                        jobs.record_parents(&job, &used)?;
                        if used.is_empty()
                            && let Some(parent) = parents.first()
                        {
                            jobs.append_warning(
                                &job,
                                format!(
                                    "the job started from the room branch without the pending \
                                     work of job {} on its files: it landed meanwhile or does \
                                     not merge cleanly",
                                    parent.job
                                ),
                            )?;
                        }
                        None
                    }
                    // The leader can change the checkout between checking it and creating the
                    // worktree.
                    Err(error) => match worktree_unavailable(room)? {
                        Some(reason) if saved.is_none() => Some(reason),
                        _ => return Err(error),
                    },
                }
            }
        };
        if guest_edit && let Some(reason) = unavailable {
            bail!("a meeting guest needs an isolated checkout to edit files: {reason}");
        }
        fallback_warning = unavailable
            .filter(|_| requested.is_some())
            .map(|reason| format!("worktree unavailable: {reason}; used the shared checkout"));
    }
    // Also refuses a guest's edit when worktrees are turned off for the call or the room.
    if guest_edit {
        let (id, checkout) = match conflict_checkout.as_ref().or(worktree.as_ref()) {
            Some(own) => (own.id(), own.path.clone()),
            None => (job.as_str(), room.workspace()),
        };
        crate::meeting::edits::require_own_checkout(room, id, "a meeting guest", &checkout)?;
    }
    // The job was queued expecting its own checkout and writes the room's after all: later jobs
    // on its files wait for it.
    if writes_workspace && worktree.is_none() && !resolving {
        jobs.record_shared_checkout(&job)?;
    }
    if let Some(saved) = &saved {
        anyhow::ensure!(
            worktree.is_some(),
            "from_saved needs a job checkout, and this call runs without one; the saved work of \
             job {} stays on its branch",
            saved.job
        );
    }
    if let Some(worktree) = &worktree {
        jobs.record_workspace_warning(&job, Some(worktree.recovery()))?;
    }
    let saved_line = match (&saved, &config.sessions.continuation) {
        (Some(saved), _) => {
            let work = jobs.record_from_saved(&job, &saved.job)?;
            let mut files: Vec<&str> = work.files.iter().take(20).map(String::as_str).collect();
            let more = work.files.len().saturating_sub(files.len());
            let more_text = format!("{more} more");
            if more > 0 {
                files.push(&more_text);
            }
            Some(format!(
                "Your checkout starts from the saved work of job {}: {}, {}.",
                saved.job,
                if files.is_empty() {
                    "no files".to_owned()
                } else {
                    files.join(", ")
                },
                work.diff_stat
            ))
        }
        (None, Continue::Job(parent)) if !resolving => jobs.unused_saved_work(parent),
        _ => None,
    };
    let workspace = (writes_workspace && worktree.is_none() && !resolving)
        .then(|| {
            let access = settings.role_access(agent, &policy, &role_policy, &role);
            Workspace::lock_for_job(room, access, &jobs, &job)
        })
        .transpose()?;
    if workspace.is_none() {
        jobs.start_workspace_run(&job)?;
    }
    anyhow::ensure!(
        configured == revision()? && role.trusted == crate::trust::is_trusted(room)?,
        "room settings or trust changed while waiting for the workspace; retry the call"
    );
    let limits = settings.account_limits(
        room.path(),
        adapter,
        config.account_name(adapter),
        config.config_dir.as_deref(),
        &Budgets::load(Some(room.path())),
    );
    limits.validate(config.account_name(adapter))?;
    let read_quota = quota_reader(adapter, room, &config);
    let measured = matches!(adapter, "claude" | "codex");
    let options = &config.sessions;
    let costs = if options.continuation == Continue::Latest(false) {
        Vec::new()
    } else {
        room.costs()?
    };
    let resume = resolve_resume_session(&jobs, agent, adapter, &config, &costs)?;
    if continues {
        // The session is picked and its lock held: fresh calls of this agent may start again.
        drop(agent_lock);
    }
    let account_dir = config.account_dir(adapter);
    let previous = || {
        costs.iter().rev().filter(|entry| {
            config.cost_agent(adapter, entry)
                && resume.as_deref() == Some(entry.session.as_str())
                && jobs.cost_matches_account(entry.job.as_deref(), account_dir.as_deref())
        })
    };
    let mut note: Option<String> = None;
    if resolving {
        note = Some("merge conflict resolution".into());
    } else if revising {
        note = Some("leader review revision".into());
    }
    let mut session = SessionRun::default();
    let resume_adapter = if revising && adapter == "local" {
        "opencode"
    } else {
        adapter
    };
    if (resolving || revising)
        && let Some(session) = &resume
        && let Some(reason) =
            crate::check::cannot_resume(resume_adapter, session, capabilities.session_continue)
    {
        bail!("{reason}");
    }
    let other_login = resume
        .as_deref()
        .map(|session| login_changed(&jobs, adapter, &config, session))
        .transpose()?
        .unwrap_or(false);
    anyhow::ensure!(
        !(other_login && (resolving || revising)),
        "the session of this job was saved under another login folder of its account, and its CLI \
         cannot resume it from this one"
    );
    let worktree = conflict_checkout.as_ref().or(worktree.as_ref());
    let isolated_room = if let Some(worktree) = worktree {
        role.protection.use_worktree(worktree);
        Some(room.in_worktree(&worktree.path))
    } else {
        None
    };
    let task = prompt;
    let mut prompt_parts = jobs.prompt_parts(&job, prompt)?;
    let run_room = isolated_room.as_ref().unwrap_or(room);
    let project = room.workspace();
    let vault = Vault::at(room.path(), &project).fenced(room.fence());
    let report = (!resolving)
        .then(|| report_form(&config, &policy, &vault))
        .flatten();
    // The fixed parts of the prompt live in the built-in role instructions (#384); a call that
    // got one of those files does not get them repeated here. A custom, missing or `default`
    // file keeps them, since its text does not carry them.
    let builtin = worker_folders::builtin_role(config.worker.as_ref());
    let builtin_writing = matches!(
        builtin,
        Some(roles::Role::Contributor | roles::Role::Operator)
    );
    let mut prompt = workspace_prompt(
        run_room,
        prompt,
        config.prompt,
        policy.notes_path.as_deref(),
        report.is_some(),
        builtin.is_none(),
    )?;
    record_prompt_append(
        &mut prompt_parts,
        task.len(),
        &prompt,
        "call_options",
        "room",
    );
    if worktree.is_some() && !resolving && !builtin_writing {
        let start = prompt.len();
        prompt.to_mut().push_str("\n\nThis checkout is reserved for your chair. Work here, with project files at their own paths; `deliverables/` is only for reports the task asks for. Roomia saves and merges your changes after the call: edits to tracked files, and new files inside the paths the call declared (`paths`, or access edit and move; end a folder with /). Any other new file holds the merge until the leader reviews it, so name the new files in your reply and remove your scratch files.");
        if vault.exists() && !config.read_only {
            prompt.to_mut().push_str(&format!(
                " Optional: to rewrite a vault note in full, put it in {}/<note name>.md; it is checked and filed after the merge.",
                crate::workspace::OUTBOX
            ));
        }
        record_prompt_append(&mut prompt_parts, start, &prompt, "worktree", "roomia");
    }
    if let Some(line) = &saved_line {
        let start = prompt.len();
        prompt.to_mut().push_str("\n\n");
        prompt.to_mut().push_str(line);
        record_prompt_append(&mut prompt_parts, start, &prompt, "saved_work", "job");
    }
    if let Some(worktree) = worktree.filter(|_| !resolving && !revising)
        && !worktree.parents().is_empty()
    {
        let start = prompt.len();
        let pending: Vec<String> = worktree
            .parents()
            .iter()
            .map(|parent| format!("job {} at commit {}", parent.job, parent.commit))
            .collect();
        prompt.to_mut().push_str(&format!(
            "\n\nYour checkout starts from the room branch plus work on your files that is not on it yet: {}. Build on it and do not undo it. Your own change lands only after that work landed.",
            pending.join(", ")
        ));
        record_prompt_append(&mut prompt_parts, start, &prompt, "pending_work", "room");
    }
    let last_context = previous().find_map(|entry| entry.metrics.context_end);
    let mut fresh_warning = None;
    if other_login {
        fresh_warning = Some(worker_folders::LOGIN_CHANGED.to_owned());
    } else if options.max_context > 0 && last_context.is_some_and(|size| size > options.max_context)
    {
        let compact_available = options.on_max_context == OnMaxContext::Compact
            && can_compact(room, adapter, options.max_context, &config);
        if let Some(fresh) = check_max_context(last_context, options, compact_available) {
            jobs.record_fresh_session(&job, fresh.fresh)?;
            fresh_warning = Some(fresh.warning());
        } else {
            session.compact = Some(options.max_context);
            session.resume.clone_from(&resume);
        }
    } else {
        session.resume.clone_from(&resume);
    }
    if let Some(warning) = fresh_warning {
        note = Some(note.map_or_else(|| warning.clone(), |note| format!("{note} {warning}")));
        jobs.append_warning(&job, warning)?;
        if let Some((id, previous_session)) =
            previous().find_map(|entry| Some((entry.job.as_deref()?, entry.session.as_str())))
        {
            let summary = jobs.previous_task(id, previous_session)?;
            let prefix = format!("{summary}\n\nCurrent task\n");
            prepend_prompt_part(&mut prompt_parts, prefix.len(), "previous_session", "job");
            prompt = format!("{prefix}{prompt}").into();
        }
    }
    let marker = room.path().join(format!(".{agent}.interrupted"));
    let interrupted = read_interrupted(&marker)?;
    let had_interruption = session
        .resume
        .as_ref()
        .is_some_and(|id| interrupted.contains(id));
    let prompt = if had_interruption {
        let prefix = "Your previous request was cancelled before it finished; ignore it unless this message repeats it.\n";
        prepend_prompt_part(&mut prompt_parts, prefix.len(), "interruption", "roomia");
        format!("{prefix}{prompt}").into()
    } else {
        prompt
    };
    let worktree_before = worktree.map(Worktree::snapshot).transpose()?;
    let forecast = if measured && !limits.is_empty() {
        jobs.quota_history()?.forecast(adapter, &config)
    } else {
        Default::default()
    };
    // Wait until session and workspace preparation are done to take the preflight reading.
    let quota = (measured || !limits.is_empty())
        .then(|| read_quota(Utc::now()).with_limits(limits.clone()));
    let quota_checked_at = Utc::now();
    if let Some(quota) = &quota {
        let check = quota.check_gate(
            forecast.for_dispatch(config.override_quota_prediction),
            quota_checked_at,
        );
        let check = check.and_then(|ask| unattended_ask(quota, ask, config.quota_approved));
        if let Some(warning) = quota.limits.warning() {
            jobs.append_warning(&job, warning.to_owned())?;
        }
        check?;
    }
    let quota_attempt = quota.as_ref().filter(|_| measured).map(|quota| {
        crate::action_cost::QuotaAttempt::start(
            adapter,
            &config,
            quota,
            quota_checked_at,
            Utc::now(),
        )
    });
    if let Some(attempt) = &quota_attempt {
        // Bookkeeping only: a failed write must not fail the job.
        let _ = jobs.record_quota_attempt(&job, attempt.clone());
    }
    let workspace_call = workspace
        .as_ref()
        .map(|workspace| workspace.start(room, &job))
        .transpose()?;
    let mut prompt = prompt;
    if !resolving
        && let Some(prepared) = jobs.prepare_vault(
            &job,
            &vault,
            task,
            worktree.map(Worktree::base),
            scope != roles::EditScope::ReadOnly,
            report.is_some(),
        )?
    {
        if !prepared.pointers.block.is_empty() {
            let start = prompt.len();
            prompt.to_mut().push_str("\n\n");
            prompt.to_mut().push_str(&prepared.pointers.block);
            record_prompt_append(&mut prompt_parts, start, &prompt, "vault_pointers", "vault");
        }
        if report.is_none()
            && let Some(draft) = prepared.draft
        {
            let sep = if prepared.pointers.block.is_empty() {
                "\n\n"
            } else {
                "\n"
            };
            // A long job always leaves a short report; a short one only notes surprises.
            let ask = if policy.requires_short_report(config.estimate) {
                "before you finish, write a short report there in the vault note format: what you \
                 changed and why, traps you hit, what the next agent should know, 3-10 lines; do \
                 not leave it empty on a job this size"
            } else {
                "fill only if you learned something; empty is normal"
            };
            let start = prompt.len();
            prompt
                .to_mut()
                .push_str(&format!("{sep}Draft: {} ({ask})", draft.display()));
            record_prompt_append(&mut prompt_parts, start, &prompt, "vault_draft", "vault");
        }
    }
    // Facts come from stored claims alone, so they do not depend on the wiki.
    if !resolving {
        let checkout = run_room.workspace();
        let declared = jobs.declared_paths(&job);
        match vault.select_facts(&checkout, task, &declared) {
            Ok(selection) if !selection.text.is_empty() => {
                let start = prompt.len();
                prompt.to_mut().push_str("\n\n");
                prompt.to_mut().push_str(&selection.text);
                record_prompt_append(&mut prompt_parts, start, &prompt, "stored_facts", "vault");
            }
            Ok(_) => {}
            Err(error) => jobs.append_warning(&job, format!("no facts given: {error:#}"))?,
        }
    }
    // The checks the merge queue runs on this job's work, so the agent does not run them
    // itself. The gate resolves its commands from the paths that changed; the call only knows
    // the paths it declared, which is the closest plan available before the work exists.
    if !resolving && writes_workspace {
        let mut changed: Vec<PathBuf> = jobs
            .declared_paths(&job)
            .iter()
            .map(PathBuf::from)
            .collect();
        if let Some(access) = jobs.declared_access(&job) {
            changed.extend(
                access
                    .edit
                    .iter()
                    .chain(&access.moved)
                    .chain(&access.shared)
                    .map(PathBuf::from),
            );
        }
        if let Some(block) = gate_commands_block(
            room,
            &policy,
            &run_room.workspace(),
            &changed,
            builtin_writing,
        ) {
            let start = prompt.len();
            prompt.to_mut().push_str("\n\n");
            prompt.to_mut().push_str(&block);
            record_prompt_append(
                &mut prompt_parts,
                start,
                &prompt,
                "automatic_gate",
                "roomia",
            );
        }
    }
    // A round that resumes the job's own session has them in that session already.
    if !((resolving || revising) && session.resume.is_some())
        && let Some(text) = worker_folders::prompt_text(adapter, &config)?
    {
        let start = prompt.len();
        prompt.to_mut().push_str("\n\n");
        prompt.to_mut().push_str(&text);
        record_prompt_append(
            &mut prompt_parts,
            start,
            &prompt,
            "role_instructions",
            "roomia",
        );
    }
    let report_requested = report.is_some();
    if let Some(form) = report {
        // The report replaces the Draft line, the verification line and the footer. With the
        // built-in role instructions the prompt keeps only the per-job form; their text holds
        // the shape (#384). Any other instructions file keeps the whole suffix, so a replaced
        // role file does not leave the reply without the format the vault parses.
        let start = prompt.len();
        prompt.to_mut().push_str("\n\n");
        if builtin.is_some() {
            prompt
                .to_mut()
                .push_str(&form.selector(config.prompt.reply_lines));
        } else {
            prompt
                .to_mut()
                .push_str(&form.suffix(config.prompt.reply_lines));
            if writes_workspace {
                prompt.to_mut().push_str(JOB_FACTS);
            }
        }
        record_prompt_append(&mut prompt_parts, start, &prompt, "report", "roomia");
    }
    if config.prompt.notes != Notes::None
        || config.prompt.reply_lines > 0
        || report.is_some()
        || config.read_only
        || worktree.is_some()
    {
        let start = prompt.len();
        prompt.to_mut().push_str("\n\n");
        prompt.to_mut().push_str(&capabilities_footer(
            &role.name,
            writes_workspace,
            worktree.is_some(),
            report.is_some(),
        ));
        record_prompt_append(&mut prompt_parts, start, &prompt, "capabilities", "roomia");
    }
    jobs.record_prompt_parts(&job, prompt_parts)?;
    jobs::update_cli(|cli| *cli = Default::default());
    if scope == roles::EditScope::Workspace || role.capabilities.room_writes {
        role.protection.reserve_worker_folders()?;
    }
    let read_only = worker_read_only(adapter, room, &config, &role)?;
    role.protection.keep_read_only(read_only);
    // Only the CLI needs the options of the worker folder, built for the checkout it runs in.
    let mut call_config = config.clone();
    worker_folders::prepare(
        &mut call_config,
        adapter,
        &run_room.workspace(),
        role.trusted,
    )?;
    let before = Audit::capture(&role)?;
    let read_only_call = (!writes_workspace)
        .then(|| workspace::ReadOnlyCall::start(room))
        .transpose()?;
    let deliverables_before = activity::DeliverablesBeforeCall::capture(
        run_room.workspace(),
        role.protection.delivery_dirs(),
    );
    let started = Instant::now();
    let started_at = SystemTime::now();
    session.save_to = Some((Jobs::new(room), job.clone()));
    let mut result = {
        let _watch = writes_workspace.then(|| activity::watch_room(run_room));
        let _share = watch_share(
            adapter,
            room,
            &config,
            &settings,
            quota.as_ref(),
            quota_checked_at,
        );
        role.protection.clear_room_read_only();
        run(run_room, &call_config, &role, &mut session, &prompt)
            .map_err(|error| explain_timeout(agent, error))
    };
    let seconds = started.elapsed().as_secs_f64();
    if let Some(mut attempt) = quota_attempt {
        let finished = Utc::now();
        attempt.finish(&read_quota(finished), finished);
        let _ = jobs.record_quota_attempt(&job, attempt);
    }
    if result
        .as_ref()
        .is_err_and(|error| provider_refusal(error).is_some())
    {
        jobs.record_limit_hit(&job)?;
    }
    let report = if let Some((worktree, before)) = worktree.zip(worktree_before.as_ref()) {
        worktree.report(before)
    } else if let Some(call) = workspace_call {
        call.finish()
    } else if let Some(call) = read_only_call {
        call.finish()
    } else {
        Ok(workspace::Report::read_only())
    }
    .map(|mut report| {
        if let Some(fallback) = fallback_warning {
            report.warning = Some(match report.warning {
                Some(warning) => format!("{fallback}\n{warning}"),
                None => fallback,
            });
        }
        report
    });
    if let Ok(turn) = &mut result {
        anyhow::ensure!(
            !revising || resume.as_deref() == Some(turn.session_id.as_str()),
            "the agent did not resume the original job session"
        );
        jobs.save_reply(&job, &turn.text)?;
        record_shell(&jobs, &job, turn);
        if let Ok(report) = &report {
            turn.warning = report.warning.clone().map(|warning| TurnReport {
                warning: Some(warning),
                merge: None,
            });
        }
        if let Some(cost_note) = &turn.cost_note {
            note = Some(match note.take() {
                Some(existing) => format!("{existing} {cost_note}"),
                None => cost_note.clone(),
            });
        }
    }
    let (mut report, report_error) = match report {
        Ok(report) => (Some(report), None),
        Err(error) => (None, Some(error)),
    };
    let violation = if let Some(report) = &mut report {
        let after = Audit::capture(&role)?;
        before.exclude_room_writes(&after, &role, report);
        before.violation(&after, &role, report)
    } else {
        None
    };
    if let Some(report) = &mut report {
        if !writes_workspace {
            // Interns use the comparison for the audit. Their results and retries
            // have always excluded workspace changes observed during the call.
            *report = workspace::Report::read_only();
        }
        jobs.record_vault_changes(&job, &vault, &run_room.workspace(), report)?;
    }
    if let Some(warning) = report.as_ref().and_then(|report| report.warning.as_ref()) {
        jobs.append_warning(&job, warning.clone())?;
    }
    let left_behind = || {
        writes_workspace
            .then(|| {
                activity::failure_note(
                    run_room,
                    report.as_ref().and_then(|report| report.changes.as_deref()),
                    started_at,
                )
            })
            .flatten()
    };
    // Any failure can leave work on disk: a timeout, a stop at the quota share, or the CLI
    // dying on the provider's 429 halfway through.
    let failure_note = result.is_err().then(left_behind).flatten();
    if let Some(note) = &failure_note
        && let Err(error) = result
    {
        result = Err(error.context(note.clone()));
    }
    let cancelled = if jobs::cancellable() {
        jobs::check_cancelled()
    } else {
        Ok(())
    };
    let measurement = if let Ok(turn) = &mut result {
        turn.seconds = seconds;
        if let Some(totals) = turn.session_totals {
            let baseline = previous().find_map(|entry| {
                entry
                    .session_totals
                    .or_else(|| entry.job.is_none().then(|| entry.usage()))
            });
            if let Some(measured) = session
                .measured
                .filter(|sample| sample.totals == Some(totals))
            {
                turn.usage = measured.usage;
            } else if session.resume.as_deref() == Some(turn.session_id.as_str())
                && let Some(baseline) = baseline
            {
                turn.usage = totals.since(baseline);
            }
        }
        Some(MeasuredUsage {
            usage: turn.usage,
            totals: turn.session_totals,
            metrics: turn.metrics,
        })
    } else {
        session.measured
    };
    // Passing the role's soft token threshold is normal for a large job that works; it is
    // only worth saying when the job also failed. Past the hard cap the violation says it.
    if let Some(measurement) = &measurement
        && role.check_usage(measurement.usage).is_ok()
        && let Some(warning) = role.usage_warning(measurement.usage)
        && result.is_err()
    {
        jobs.append_warning(&job, warning.clone())?;
        eprintln!("Warning: {warning}");
    }
    let session_id = result
        .as_ref()
        .ok()
        .map(|turn| turn.session_id.as_str())
        .or(session.observed.as_deref())
        .or(session.resume.as_deref());
    // Past the role's hard token cap roomia stops the job and saves its work (C13): a stop at a
    // limit, not a scope violation. The adapters' own mid-run check ends the run with the same
    // error.
    let hard_cap = measurement
        .as_ref()
        .and_then(|measurement| role.check_usage(measurement.usage).err())
        .or_else(|| {
            result
                .as_ref()
                .err()
                .and_then(|error| error.downcast_ref::<roles::HardCapReached>().cloned())
        });
    let used_tokens = measurement
        .as_ref()
        .map_or(0, |measurement| roles::weighted_tokens(measurement.usage));
    let (unchanged, changes, warning) = match report {
        Some(report) => (report.unchanged, report.changes, report.warning),
        None => (false, None, None),
    };
    let did_work = changes
        .as_deref()
        .is_some_and(|changes| !changes.trim().is_empty());
    if session_id.is_some() || changes.is_some() || warning.is_some() || violation.is_some() {
        jobs.record_call(
            &job,
            session_id,
            changes,
            warning.or_else(|| worktree.map(Worktree::recovery)),
            violation.clone(),
        )?;
    }
    if let Some(id) = session_id {
        if cancelled.is_err()
            || hard_cap.is_some()
            || result.as_ref().is_err_and(|err| {
                err.is::<CallTimeout>()
                    || err.is::<crate::share_watch::ShareReached>()
                    || provider_refusal(err).is_some()
            })
        {
            mark_interrupted(room, &marker, id, true)?;
        } else if result.is_ok() && had_interruption {
            mark_interrupted(room, &marker, id, false)?;
        }
        if result.is_ok() || session.observed.is_some() {
            room.set_session(agent, id)?;
        }
        if let Some(measurement) = measurement {
            room.log_cost(CostEntry {
                time: Utc::now(),
                agent: agent.into(),
                account: config.account.clone(),
                role: Some(role.name.clone()),
                model: config.effective_model(adapter),
                effort: config.effort,
                note,
                input_tokens: measurement.usage.input_tokens,
                cached_tokens: measurement.usage.cached_tokens,
                output_tokens: measurement.usage.output_tokens,
                seconds,
                session: id.into(),
                job: Some(job.clone()),
                metrics: measurement.metrics,
                session_totals: measurement.totals,
            })?;
        }
    }
    if let Some(error) = report_error {
        return Err(error);
    }
    if let Some(violation) = violation {
        bail!("{violation}");
    }
    cancelled?;
    let stopped = StoppedRun {
        room,
        jobs: &jobs,
        job: &job,
        worktree: if resolving { None } else { worktree },
        account: config.account_name(adapter),
        tokens: used_tokens,
        seconds,
    };
    if let Some(cap) = hard_cap {
        return Err(stopped.stop(cap.into(), did_work, deliverables_before.kept_changes()));
    }
    let result = match result {
        Err(error) => Err(stopped.stop(error, did_work, None)),
        ok => ok,
    };
    if let Some(error) = session.bookkeeping_error {
        return Err(error);
    }
    jobs::take_log_error()?;
    if resolving {
        return result.map(|turn| (turn, None));
    }
    let keep_facts = |turn: &Turn, head: Option<&str>| {
        if writes_workspace
            && report_requested
            && let Err(error) = jobs.keep_job_facts(&job, &turn.text, head)
        {
            eprintln!("Warning: could not save facts of job {job}: {error:#}");
        }
    };
    if let Some(worktree) = worktree {
        let turn = result?;
        let head = seal_turn(room, &jobs, &job, &vault, worktree, &turn)?;
        keep_facts(&turn, Some(&head));
        jobs.save_merge_result(&job, turn.result(adapter, &config))?;
        return Ok((turn, Some(head)));
    }
    if let Err(error) = &result {
        let refused = error.is::<crate::adapters::local::LocalPowerUnavailable>()
            || provider_refusal(error).is_some();
        jobs::update_cli(|cli| {
            let can_retry =
                if let Some(limit) = error.downcast_ref::<crate::adapters::opencode::FreeLimit>() {
                    limit.before_work && !cli.replied
                } else {
                    !cli.succeeded && (!cli.spawned || !cli.replied || refused)
                };
            cli.retry_safe = unchanged
                && failure_note.is_none()
                && can_retry
                && !error.is::<crate::share_watch::ShareReached>();
        });
    }
    result.map(|turn| {
        keep_facts(&turn, None);
        (turn, None)
    })
}
