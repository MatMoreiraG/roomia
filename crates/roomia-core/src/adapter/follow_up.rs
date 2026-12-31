use super::{Config, Effort, Turn};
use crate::call_policy::Continue;
use crate::call_policy::MergePolicy;
use crate::call_policy::Notes;
use crate::call_policy::OnConflict;
use crate::call_policy::PromptOptions;
use crate::call_policy::RoomPolicy;
use crate::instances::Instance;
use crate::jobs::Jobs;
use crate::jobs::SessionJob;
use crate::roles;
use crate::roles::Resolved;
use crate::room::Room;
use crate::route::Settings;
use crate::workspace::Worktree;
use anyhow::Context;
use anyhow::Result;
use anyhow::bail;
use serde_json::Value;
use std::cell::RefCell;
use std::path::Path;

thread_local! {
    pub(super) static CONFLICT_CHECKOUT: RefCell<Option<String>> = const { RefCell::new(None) };
    pub(super) static REVIEW_REVISION: RefCell<Option<String>> = const { RefCell::new(None) };
    // The job whose fix round the next `call` runs; that call takes it.
    pub(super) static MERGE_FIX: RefCell<Option<String>> = const { RefCell::new(None) };
}

#[cfg(unix)]
thread_local! {
    pub(super) static BATCH_FIX_LOCK: RefCell<Option<std::fs::File>> = const { RefCell::new(None) };
}

/// Why a follow-up cannot use the recorded session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResumeRefusal {
    SessionGone,
    OtherAccount,
    OtherWorkerLogin,
    OtherRole,
    UnsupportedAdapter,
    ContextOverLimit(super::MaxContextFresh),
}

impl ResumeRefusal {
    pub fn session_gone(self) -> bool {
        self == Self::SessionGone
    }

    pub fn other_account(self) -> bool {
        self == Self::OtherAccount
    }

    pub fn other_worker_login(self) -> bool {
        self == Self::OtherWorkerLogin
    }

    pub fn other_role(self) -> bool {
        self == Self::OtherRole
    }

    pub fn unsupported_adapter(self) -> bool {
        self == Self::UnsupportedAdapter
    }

    pub fn context_limit(self) -> Option<super::MaxContextFresh> {
        match self {
            Self::ContextOverLimit(limit) => Some(limit),
            _ => None,
        }
    }
}

impl Config {
    /// A finished job supplies a session to a new call. A job holding a conversation
    /// must instead go through the turn queue and its round-trip checks.
    pub fn finished_session(
        &self,
        room: &Room,
        adapter: &str,
        job: &str,
        expected: Option<&str>,
        fresh: bool,
    ) -> Result<String> {
        let jobs = Jobs::new(room);
        // `resume_eligibility` refuses another account, in the words of the other refusals.
        let saved = jobs.session_job_with_costs(job, Some(self.agent(adapter)), &room.costs()?)?;
        let record = jobs.status(Some(&format!("id {}", saved.id)))?;
        let status: crate::jobs::Status = serde_json::from_value(record["status"].clone())?;
        anyhow::ensure!(!status.pending(), "{} is still pending", saved.label);
        anyhow::ensure!(
            record["conversation"].is_null(),
            "{} holds an open conversation; use --conversation --continue {}",
            saved.label,
            saved.id
        );
        anyhow::ensure!(
            record["session"].as_str() == Some(&saved.session)
                && expected.is_none_or(|target| target == saved.session),
            "the session of job {} changed since the reply was planned",
            saved.id
        );
        // Session IDs can coincide across logins. Check the selected job itself as
        // well as the latest use of the session in resume_eligibility.
        let (_, original) = jobs.conflict_author(&saved.id)?;
        let recorded_role = original
            .role
            .as_deref()
            .context("the job has no recorded role")?;
        // A reply that names no expected shell runs a senior job as junior. A job that was cut
        // off may go on with that lesser access; a finished one keeps its exact role.
        let lowered = status != crate::jobs::Status::Done
            && roles::current_name(recorded_role) == roles::Role::Operator.name()
            && self.role.as_deref() == Some(roles::Role::Contributor.name());
        let required_role = (!lowered).then_some(recorded_role);
        let refusal = if original.worker_login() != self.worker_login() {
            ResumeRefusal::OtherWorkerLogin
        } else {
            match self.resume_eligibility(room, adapter, Some(&saved), required_role)? {
                Ok(()) => return Ok(saved.session),
                Err(refusal) => refusal,
            }
        };
        if let Some(limit) = refusal.context_limit() {
            anyhow::ensure!(fresh, "{}", limit.refusal());
            return Ok(saved.session);
        }
        if refusal.other_role() {
            bail!(
                "{} ran as {recorded_role}, and this reply would run as {}, or that role cannot \
                 continue a session; name the job's role, and for senior pass expected_shell or shell_free",
                saved.label,
                self.role.as_deref().unwrap_or("the default role")
            );
        }
        bail!("{}", session_refusal(refusal, &saved.id, adapter))
    }

    /// A cached worker login can expire or change while a turn waits for a chair.
    pub fn recheck_worker_login(&self, room: &Room, instance: &Instance) -> Result<()> {
        let adapter = instance.adapter().name();
        if !crate::worker_folders::supports(adapter) {
            return Ok(());
        }
        use crate::instances::{LoginCheck, LoginState};
        let account = crate::worker_folders::login_account(adapter, self.config_dir.as_deref());
        let current = if let Some(account) = account {
            let dir = crate::worker_folders::login_dir(&account)?;
            match instance.adapter().login_state_in(
                &dir,
                &room.workspace(),
                LoginCheck::ForceRefresh,
            ) {
                LoginState::LoggedIn => Some(roomia_platform::fs::canonicalize(&dir)?),
                LoginState::LoggedOut => None,
                LoginState::Unknown => bail!("cannot verify the worker login of {account}"),
            }
        } else {
            None
        };
        anyhow::ensure!(
            current.as_deref() == self.worker_login(),
            "the worker login of {} changed since the turn was planned",
            instance.name()
        );
        Ok(())
    }

    /// Read-only preflight for an exact recorded session. Pass None for a missing
    /// session or an unrecorded legacy role. Storage and policy errors propagate
    /// separately from a refusal. This cannot probe the provider's session store.
    pub fn resume_eligibility(
        &self,
        room: &Room,
        adapter: &str,
        saved: Option<&SessionJob>,
        recorded_role: Option<&str>,
    ) -> Result<Result<(), ResumeRefusal>> {
        use ResumeRefusal::*;
        let Some(saved) = saved.filter(|job| !job.session.trim().is_empty()) else {
            return Ok(Err(SessionGone));
        };
        if saved.agent != self.agent(adapter) || !self.matches_account(adapter, saved) {
            return Ok(Err(OtherAccount));
        }
        let jobs = Jobs::new(room);
        if super::session::login_changed(&jobs, adapter, self, &saved.session)? {
            return Ok(Err(OtherWorkerLogin));
        }
        let role = call_role(room, adapter, self)?;
        if recorded_role.is_some_and(|name| name != role.role.name())
            || !role.capabilities.session_continue
        {
            return Ok(Err(OtherRole));
        }
        if crate::check::cannot_resume(adapter, &saved.session, true).is_some() {
            return Ok(Err(UnsupportedAdapter));
        }
        if self.sessions.max_context != 0
            && let Some(limit) = super::session::context_limit(
                room,
                &jobs,
                adapter,
                self,
                &room.costs()?,
                &saved.session,
            )
        {
            return Ok(Err(ContextOverLimit(limit)));
        }
        Ok(Ok(()))
    }
}

/// The session `job` continues, refused when `config` is on another account than the job's.
fn previous_session(
    room: &Room,
    jobs: &Jobs,
    job: &str,
    agent: &str,
    adapter: &str,
    config: &Config,
) -> Result<SessionJob> {
    let previous = jobs.session_job_with_costs(job, Some(agent), &room.costs()?)?;
    anyhow::ensure!(
        config.matches_account(adapter, &previous),
        "the original account for job {job} changed"
    );
    Ok(previous)
}

/// The agent of `job` and the call that resumes its session for a fix round, or why that is not
/// possible.
fn fix_author(room: &Room, jobs: &Jobs, job: &str) -> Result<(Instance, Config)> {
    let (agent, config) = jobs.conflict_author(job)?;
    let (instance, mut config) =
        checkout_call_config(room, &agent, config, Continue::Job(job.into()))?;
    jobs.keep_limits(job, &mut config)?;
    // The job already runs with this role: if it is above the agent's highest one, the user
    // approved that before the job started.
    config.role_approved = true;
    let adapter = instance.adapter().name();
    let previous = previous_session(room, jobs, job, &agent, adapter, &config)?;
    let role = call_role(room, adapter, &config)?;
    if let Some(reason) = crate::check::cannot_resume(
        adapter,
        &previous.session,
        role.capabilities.session_continue,
    ) {
        bail!("{reason}");
    }
    Ok((instance, config))
}

/// Why a fix round cannot resume the session of `job`, or `None` when it can.
pub(crate) fn cannot_fix(room: &Room, job: &str) -> Option<String> {
    fix_author(room, &Jobs::new(room), job)
        .err()
        .map(|error| format!("{error:#}"))
}

/// Resumes the author of `job`, whose tests failed in the merge queue, in its checkout and
/// session with `prompt`, and seals what it leaves (#350). The job holds a chair.
pub(crate) fn fix_failed_merge(room: &Room, job: &str, prompt: &str) -> Result<Turn> {
    let jobs = Jobs::new(room);
    let (instance, config) = fix_author(room, &jobs, job)?;
    jobs.as_job(job, || {
        let previous = MERGE_FIX.replace(Some(job.into()));
        let result = instance.adapter().adapter(config).call(room, prompt);
        MERGE_FIX.set(previous);
        result
    })
    .map_err(|error| match Worktree::load(room, job) {
        Ok(worktree) if !jobs.stopped_at_limit(job) => error.context(worktree.recovery()),
        _ => error,
    })
}

pub(super) fn call_role(room: &Room, adapter: &str, config: &Config) -> Result<Resolved> {
    let mut role = Settings::load(room.path())?.resolve_adapter_role(
        room,
        &roles::Policy::load(room)?,
        config.agent(adapter),
        adapter,
        config.role.as_deref(),
        config.role_approved,
    )?;
    if let Some(reason) = crate::contract::role_refusal(adapter, role.role) {
        bail!("{reason}");
    }
    config.restrict_role(adapter, &mut role)?;
    Ok(role)
}

pub fn send_back_for_review(room: &Room, selector: &str, note: &str) -> Result<Value> {
    check_send_back_note(room, note)?;
    let jobs = Jobs::new(room);
    jobs.run_review_revision(selector, note, |job| revise(room, &jobs, job, note))
}

/// Like [`send_back_for_review`], but a detached runner calls the agent (#326) and this returns
/// the job's state at once.
pub fn hand_off_send_back(room: &Room, selector: &str, note: &str) -> Result<Value> {
    check_send_back_note(room, note)?;
    Jobs::new(room).hand_off_revision(room, selector, note, None)
}

/// [`hand_off_send_back`] for a caller that is not roomia itself (the app): `program` is the
/// `roomia` to run.
pub fn hand_off_send_back_by(
    room: &Room,
    selector: &str,
    note: &str,
    program: &Path,
) -> Result<Value> {
    check_send_back_note(room, note)?;
    Jobs::new(room).hand_off_revision(room, selector, note, Some(program))
}

/// The runner's part of [`hand_off_send_back`].
pub fn run_handed_off_send_back(room: &Room, id: &str, note: &str) -> Result<()> {
    let jobs = Jobs::new(room);
    jobs.run_handed_off_revision(id, |job| revise(room, &jobs, job, note))
}

fn check_send_back_note(room: &Room, note: &str) -> Result<()> {
    if RoomPolicy::load(room.path())?.check.enabled
        && let Some(request) = crate::prompt_checks::asks_to_run_tests(note)
    {
        bail!(
            "The send-back note asks the agent to run tests ({request}). The merge queue runs them."
        );
    }
    Ok(())
}

/// Resumes the author of `job` in its checkout and session with the leader's note.
fn revise(room: &Room, jobs: &Jobs, job: &str, note: &str) -> Result<Value> {
    let (agent, config) = jobs.conflict_author(job)?;
    let (instance, config) = checkout_call_config(room, &agent, config, Continue::Job(job.into()))?;
    let adapter = instance.adapter().name();
    previous_session(room, jobs, job, &agent, adapter, &config)?;
    let prompt = format!(
        "The leader sent your work back for revision. Continue in this checkout and address their \
         note.\n\n{}",
        note.trim()
    );
    let previous = REVIEW_REVISION.replace(Some(job.into()));
    let result = instance
        .adapter()
        .adapter(config.clone())
        .call(room, &prompt);
    REVIEW_REVISION.replace(previous);
    result.map(|turn| {
        let mut result = turn.result(adapter, &config);
        result["id"] = job.into();
        result
    })
}

/// `call_agent`/`roomia call` `conversation` turn (#249): a follow-up on a job holding an open
/// conversation re-runs the agent on the same job record with the job's session, the way a
/// review revision does. The record keeps its chair and the turn's reply becomes its new
/// result. `task` is the leader's next message; the session carries the earlier turns. `strict`
/// is the quota check the runner makes, as in the plan of a fresh call.
pub fn conversation_turn(room: &Room, selector: &str, task: &str, strict: bool) -> Result<Value> {
    let jobs = Jobs::new(room);
    let id = jobs.submit_conversation_turn(room, selector, task, strict)?;
    jobs.wait(&format!("id {id}"), None)
}

/// A recorded conversation turn refused before anything was sent to the agent. The error under
/// it says why.
#[derive(Debug)]
pub(crate) struct TurnRefused;

impl std::fmt::Display for TurnRefused {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("conversation turn refused, nothing was sent to the agent")
    }
}

/// The runner's part of [`conversation_turn`]: claims the turn recorded on job `id` and runs it
/// in the session it names. `check` makes the policy and quota checks of a fresh call on the
/// instance, the call's configuration and the message, after the session checks. A refusal is
/// the returned error, which `Jobs::run` records on the job.
pub fn run_conversation_turn(
    room: &Room,
    id: &str,
    check: impl FnOnce(&Instance, &mut Config, &str) -> Result<()>,
) -> Result<Value> {
    run_conversation_turn_with(room, id, check, |instance, config, message| {
        instance.adapter().adapter(config).call(room, message)
    })
}

pub(crate) fn run_conversation_turn_with(
    room: &Room,
    id: &str,
    check: impl FnOnce(&Instance, &mut Config, &str) -> Result<()>,
    run: impl FnOnce(&Instance, Config, &str) -> Result<Turn>,
) -> Result<Value> {
    let jobs = Jobs::new(room);
    let prepare = || -> Result<_> {
        let turn = jobs.claim_conversation_turn(id)?;
        let (instance, mut config) = conversation_call(room, &jobs, id, &turn.target_session)?;
        check(&instance, &mut config, &turn.message)?;
        Ok((instance, config, turn.message))
    };
    let (instance, config, message) = prepare().context(TurnRefused)?;
    crate::jobs::check_cancelled()?;
    let turn = run(&instance, config.clone(), &message)?;
    let mut result = turn.result(instance.adapter().name(), &config);
    result["id"] = id.into();
    Ok(result)
}

/// The call that resumes `target_session` for a turn of the conversation on `job`, or why that
/// session cannot take it.
fn conversation_call(
    room: &Room,
    jobs: &Jobs,
    job: &str,
    target_session: &str,
) -> Result<(Instance, Config)> {
    let (agent, mut config) = jobs.conflict_author(job)?;
    config.read_only = true;
    let (instance, mut config) =
        checkout_call_config(room, &agent, config, Continue::Job(job.into()))?;
    // Unlike a round that finishes the job's own changes, a turn keeps to the agent's context
    // limit, like any other call that continues a job (#375).
    let limits = Settings::load(room.path())?
        .call_sessions(instance.name(), &RoomPolicy::load(room.path())?);
    config.sessions.max_context = limits.max_context;
    config.sessions.on_max_context = limits.on_max_context;
    let adapter = instance.adapter().name();
    let saved = previous_session(room, jobs, job, &agent, adapter, &config)?;
    anyhow::ensure!(
        saved.session == target_session,
        "the session of job {job} changed since the turn was recorded"
    );
    if let Err(refusal) =
        config.resume_eligibility(room, adapter, Some(&saved), config.role.as_deref())?
    {
        bail!("{}", session_refusal(refusal, job, adapter));
    }
    if config.worker_login().is_some() {
        config.recheck_worker_login(room, &instance)?;
    }
    Ok((instance, config))
}

fn session_refusal(refusal: ResumeRefusal, job: &str, adapter: &str) -> String {
    match refusal {
        ResumeRefusal::SessionGone => format!("job {job} has no session"),
        ResumeRefusal::OtherAccount => format!("job {job} belongs to a different account"),
        ResumeRefusal::OtherWorkerLogin => {
            format!("the session of job {job} was saved under another login folder of its account")
        }
        ResumeRefusal::OtherRole => {
            format!("the role of job {job} changed or cannot continue a session")
        }
        ResumeRefusal::UnsupportedAdapter => format!("{adapter} cannot resume a headless session"),
        ResumeRefusal::ContextOverLimit(limit) => format!(
            "the last context of the session of job {job} ({} tokens) exceeds max_context ({}); \
             to go on, continue the job without conversation and pass max_context or fresh",
            limit.fresh.last_context, limit.fresh.max_context
        ),
    }
}

pub(crate) fn resolve_merge_conflict(
    room: &Room,
    job: &str,
    policy: &MergePolicy,
    prompt: &str,
) -> Result<()> {
    resolve_merge_conflict_with(room, job, policy, prompt, |instance, config, prompt| {
        instance.adapter().adapter(config).call(room, prompt)
    })
}

pub(crate) fn resolve_merge_conflict_with(
    room: &Room,
    job: &str,
    policy: &MergePolicy,
    prompt: &str,
    run: impl FnOnce(&Instance, Config, &str) -> Result<Turn>,
) -> Result<()> {
    let jobs = Jobs::new(room);
    let (agent, config) = match policy.on_conflict {
        OnConflict::SameAgent => jobs.conflict_author(job)?,
        OnConflict::Resolver => (policy.resolver_agent.trim().to_owned(), Config::default()),
        OnConflict::AskLeader => bail!("no conflict resolution agent requested"),
    };
    let continuation = match policy.on_conflict {
        OnConflict::SameAgent => Continue::Job(job.to_owned()),
        _ => Continue::Latest(false),
    };
    let (instance, config) = checkout_call_config(room, &agent, config, continuation)?;
    let adapter = instance.adapter().name();
    CONFLICT_CHECKOUT.with(|checkout| {
        let previous = checkout.replace(Some(job.to_owned()));
        // The resolver works for this job, in the chair the merge queue took for it.
        let result = jobs.run_in_chair_of(
            job,
            adapter,
            &config,
            prompt,
            |_| run(&instance, config.clone(), prompt),
            |turn| turn.result(adapter, &config),
        );
        checkout.replace(previous);
        result.with_context(|| format!("conflict resolution call to {agent} failed"))?;
        Ok(())
    })
}

/// The call of the automatic reviewer for `job` (#226), through the same path as any call: its
/// role, quota and limit checks apply. It only reads and has no shell (the intern role), starts
/// a fresh session and runs in a chair the job takes for it. Returns the reply.
pub(crate) fn call_reviewer_with(
    room: &Room,
    job: &str,
    agent: &str,
    model: Option<String>,
    prompt: &str,
    run: &dyn Fn(&Instance, Config, &str) -> Result<Turn>,
) -> Result<String> {
    let config = Config {
        role: Some("intern".into()),
        read_only: true,
        model,
        effort: Some(Effort::Low),
        ..Config::default()
    };
    let (instance, mut config) =
        checkout_call_config(room, agent, config, Continue::Latest(false))?;
    config.prompt = PromptOptions {
        notes: Notes::None,
        reply_lines: 0,
        report: false,
    };
    let adapter = instance.adapter().name();
    let jobs = Jobs::new(room);
    jobs.seat_helper(job, "automatic review")?;
    let result = jobs.run_in_chair_of(
        job,
        adapter,
        &config,
        prompt,
        |_| run(&instance, config.clone(), prompt),
        |turn| turn.result(adapter, &config),
    );
    jobs.unseat_resolver(job)?;
    Ok(result?.text)
}

fn checkout_call_config(
    room: &Room,
    agent: &str,
    mut config: Config,
    continuation: Continue,
) -> Result<(Instance, Config)> {
    let settings = Settings::load(room.path())?;
    let instance = Instance::resolve(room, &settings, agent)?;
    let room_policy = RoomPolicy::load(room.path())?;
    (config.timeout, config.hard_timeout, _) = settings.call_limits(instance.name(), &room_policy);
    config.args = settings.args(instance.name()).to_vec();
    let general = crate::settings::SettingsFile::load_default()
        .map(|file| file.settings().clone())
        .unwrap_or_default();
    config.model = config.model.or_else(|| {
        settings
            .default_model(instance.name(), &general)
            .map(str::to_owned)
    });
    config.effort = config.effort.or_else(|| settings.effort(instance.name()));
    config.sessions.continuation = continuation;
    // This round must use the exact requested session even when it is over the context limit
    // that would normally make an adapter start fresh with a summary.
    config.sessions.max_context = 0;
    instance.configure(&mut config);
    if instance.dir().is_some()
        && let Some(login) = instance.login()
    {
        let account = crate::accounts::find(login)?
            .with_context(|| format!("account {login} no longer exists"))?;
        // An account set up earlier with a saved token or key still signs in with it (#340); one
        // that uses its CLI's own login gives nothing here.
        let env = crate::accounts::saved_login_env(&account)?;
        config.env.0.extend(env);
    }
    config.hidden_account_dirs = crate::accounts::all()
        .iter()
        .flat_map(crate::accounts::Account::session_dirs)
        .chain(settings.config_dirs())
        .collect();
    Ok((instance, config))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapter::{Usage, call, max_context_refusal, turn};
    use crate::quota;
    use serde_json::json;
    use std::env;
    use std::fs;
    use std::process::Command;

    #[test]
    fn a_newer_job_with_the_same_session_cannot_replace_the_selected_worker_login() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        let config = Config {
            role: Some("junior".into()),
            ..Config::default()
        };
        let finish = |config: &Config| {
            jobs.run_sync(
                "codex",
                config,
                "First task",
                |id| Ok(json!({"id": id, "text": "Done", "session_id": "same-id"})),
                Value::clone,
            )
        };
        let first = finish(&Config {
            worker: Some(crate::worker_folders::WorkerCall::login_only(
                temp.path().join("worker"),
            )),
            ..config.clone()
        })?;
        let second = finish(&config)?;
        let id = first["id"].as_str().context("first job")?;
        let error = config
            .finished_session(&room, "codex", id, Some("same-id"), true)
            .unwrap_err();
        assert!(
            error.to_string().contains("another login folder"),
            "{error}"
        );
        let id = second["id"].as_str().context("second job")?;
        assert_eq!(
            config.finished_session(&room, "codex", id, Some("same-id"), false)?,
            "same-id"
        );
        Ok(())
    }

    #[test]
    fn resume_checks_the_recorded_identity() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let mut config = Config::default();
        let mut saved = SessionJob {
            id: "job".into(),
            label: "job".into(),
            agent: "codex".into(),
            account: None,
            config_dir: None,
            session: " ".into(),
        };
        assert_eq!(
            config.resume_eligibility(&room, "codex", None, None)?,
            Err(ResumeRefusal::SessionGone)
        );
        assert_eq!(
            config.resume_eligibility(&room, "codex", Some(&saved), None)?,
            Err(ResumeRefusal::SessionGone)
        );
        saved.session = "session".into();
        saved.account = Some("another".into());
        assert_eq!(
            config.resume_eligibility(&room, "codex", Some(&saved), None)?,
            Err(ResumeRefusal::OtherAccount)
        );
        saved.account = None;
        config.worker = Some(crate::worker_folders::WorkerCall {
            login: Some(temp.path().join("other")),
            ..Default::default()
        });
        assert_eq!(
            config.resume_eligibility(&room, "codex", Some(&saved), None)?,
            Err(ResumeRefusal::OtherWorkerLogin)
        );
        config.worker = None;
        let role = call_role(&room, "codex", &config)?.role;
        let other = if role.name() == "senior" {
            "junior"
        } else {
            "senior"
        };
        assert_eq!(
            config.resume_eligibility(&room, "codex", Some(&saved), Some(other))?,
            Err(ResumeRefusal::OtherRole)
        );
        Ok(())
    }

    /// #340: a follow-up on a job hands the CLI the key saved for its account, and a login account
    /// gets none, whether from a file left in its folder or from the caller's environment.
    #[test]
    fn a_follow_up_call_signs_in_with_the_saved_key_of_its_account() -> Result<()> {
        const CHILD: &str = "ROOMIA_SAVED_LOGIN_TEST_CHILD";
        if env::var_os(CHILD).is_none() {
            let home = crate::canonical_tempdir()?;
            let output = Command::new(env::current_exe()?)
                .args([
                    "--exact",
                    "adapter::follow_up::tests::a_follow_up_call_signs_in_with_the_saved_key_of_its_account",
                ])
                .env(CHILD, "1")
                .env("HOME", home.path())
                .env("XDG_CONFIG_HOME", home.path().join(".config"))
                .env("XDG_DATA_HOME", home.path().join("data"))
                .env("XDG_STATE_HOME", home.path().join("state"))
                .env("XDG_CACHE_HOME", home.path().join("cache"))
                .env("ANTHROPIC_API_KEY", "inherited")
                .output()?;
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                output.status.success() && stdout.contains("1 passed"),
                "stdout: {stdout}\nstderr: {stderr}"
            );
            return Ok(());
        }

        let root = quota::config_root().context("no config folder")?;
        let dir = root.join("accounts/claude2");
        roomia_platform::fs::create_private_dir(&dir)?;
        let file = dir.join(".roomia-secret");
        roomia_platform::fs::write_private(&file, b"sk-fake-saved\n")?;
        let temp = crate::canonical_tempdir()?;
        let room = Room::init(temp.path())?;
        for (auth, key) in [("key", Some("sk-fake-saved")), ("login", None)] {
            let accounts = json!({"claude2": {"service": "claude", "dir": dir, "auth": auth}});
            fs::write(root.join("accounts.json"), accounts.to_string())?;
            let config = Config::default();
            let (_, config) =
                checkout_call_config(&room, "claude2", config, Continue::Latest(false))?;
            assert!(!format!("{config:?}").contains("sk-fake-saved"));
            assert!(config.hidden_account_dirs.contains(&dir));
            let mut cmd = Command::new("true");
            config.env_args(&mut cmd, "claude");
            let envs: std::collections::BTreeMap<_, _> = cmd.get_envs().collect();
            assert_eq!(
                envs[std::ffi::OsStr::new("ANTHROPIC_API_KEY")],
                key.map(std::ffi::OsStr::new),
                "{auth}"
            );
        }
        assert_eq!(fs::read_to_string(file)?, "sk-fake-saved\n");
        Ok(())
    }

    /// What the agent of a guest's call gets: no shell, and a sandbox that keeps the room
    /// read-only also when the account turns its own off.
    fn assert_guest_restrictions(
        room: &Room,
        config: &Config,
        role: &Resolved,
        resume: Option<&str>,
    ) {
        use crate::platform::{SandboxMode, effective_sandbox_mode};
        assert_eq!(role.role, roles::Role::Contributor);
        assert!(role.capabilities.shell.is_empty());
        assert!(!role.capabilities.room_writes);
        assert!(!role.room_writable());
        assert_eq!(
            effective_sandbox_mode(Some(role), SandboxMode::Off),
            SandboxMode::Required
        );
        let session = crate::adapter::SessionRun {
            resume: resume.map(str::to_owned),
            ..Default::default()
        };
        let cmd = crate::adapters::Codex(config.clone()).headless_cmd(
            room,
            &session,
            "prompt",
            Some(role),
        );
        let args: Vec<_> = cmd.get_args().map(|arg| arg.to_string_lossy()).collect();
        assert!(
            args.iter().any(|arg| arg == "features.shell_tool=false"),
            "{args:?}"
        );
        assert_eq!(args.iter().any(|arg| arg == "resume"), resume.is_some());
    }

    #[test]
    fn a_meeting_guest_keeps_its_restrictions_on_first_and_resumed_attempts() -> Result<()> {
        for read_only in [true, false] {
            // An editing guest runs only in a checkout of its own.
            let (temp, room, _) = crate::adapter::test_support::git_room()?;
            let jobs = Jobs::new(&room);
            let first = Config {
                home: temp.path().to_path_buf(),
                role: Some("junior".into()),
                worktree: Some(!read_only),
                meeting_guest: true,
                read_only,
                ..Config::default()
            };
            let scope = if read_only {
                roles::EditScope::ReadOnly
            } else {
                roles::EditScope::Workspace
            };
            call(
                "codex",
                &room,
                &first,
                "Speak",
                |room, config, role, _, _| {
                    assert_guest_restrictions(room, config, role, None);
                    assert_eq!(role.capabilities.scope(), scope);
                    turn(Some("sess-1"), Some("First reply"), Usage::default())
                },
            )?;
            let id = room
                .costs()?
                .into_iter()
                .next()
                .and_then(|entry| entry.job)
                .context("first job id")?;

            // The guest's next turn in its conversation.
            let (_, next) = conversation_call(&room, &jobs, &id, "sess-1")?;
            assert!(next.meeting_guest && next.read_only);
            let role = call_role(&room, "codex", &next)?;
            assert_guest_restrictions(&room, &next, &role, Some("sess-1"));
            assert_eq!(role.capabilities.scope(), roles::EditScope::ReadOnly);

            // A review revision, a merge fix and a merge conflict resume the job this way.
            let (agent, author) = jobs.conflict_author(&id)?;
            let (_, again) =
                checkout_call_config(&room, &agent, author, Continue::Job(id.clone()))?;
            assert!(again.meeting_guest);
            let role = call_role(&room, "codex", &again)?;
            assert_guest_restrictions(&room, &again, &role, Some("sess-1"));
            assert_eq!(role.capabilities.scope(), roles::EditScope::Workspace);
        }
        Ok(())
    }

    // Senior is on by default only on Linux.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_meeting_guest_is_refused_where_its_restrictions_cannot_be_enforced() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        for (adapter, reason) in [
            ("cursor", "cannot turn its shell off"),
            ("devin", "cannot turn its shell off"),
            ("codex", "at most the junior role"),
        ] {
            let mut config = Config {
                home: temp.path().to_path_buf(),
                role: Some("senior".into()),
                role_approved: true,
                worktree: Some(false),
                ..Config::default()
            };
            // Any other call may have this role.
            call_role(&room, adapter, &config)?;
            config.meeting_guest = true;
            let first = call(adapter, &room, &config, "Speak", |_, _, _, _, _| {
                panic!("{adapter} ran as a meeting guest")
            })
            .err()
            .context("the first attempt was not refused")?;
            let resumed = call_role(&room, adapter, &config)
                .err()
                .context("the resumed attempt was not refused")?;
            for error in [first, resumed] {
                let error = format!("{error:#}");
                assert!(error.contains(reason), "{adapter}: {error}");
            }
        }
        Ok(())
    }

    /// #375: a fix round resumes its job's session however large it is, so nothing refuses it.
    #[test]
    fn a_fix_round_over_max_context_is_not_refused() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        let first_config = Config {
            home: temp.path().to_path_buf(),
            worktree: Some(false),
            ..Config::default()
        };
        call(
            "codex",
            &room,
            &first_config,
            "First task",
            |_, _, _, _, _| {
                let mut reply = turn(Some("sess-1"), Some("First reply"), Usage::default())?;
                reply.metrics.context_end = Some(500_000);
                Ok(reply)
            },
        )?;
        let first_id = room
            .costs()?
            .into_iter()
            .next()
            .and_then(|entry| entry.job)
            .context("first job id")?;
        let (_, config) =
            checkout_call_config(&room, "codex", first_config, Continue::Job(first_id))?;
        assert_eq!(config.sessions.max_context, 0);
        assert_eq!(max_context_refusal(&room, &jobs, "codex", &config), None);
        Ok(())
    }
}
