use super::*;
use crate::{instances::Agent, meeting::Meeting, roles::Policy};

/// What a job records about the worker part of its call: nothing when there is nothing to say.
pub(super) fn used_worker(config: &Config) -> Option<WorkerCall> {
    config
        .worker
        .clone()
        .filter(|worker| worker.record().is_some())
}

/// A metadata-only description of text in the final prompt sent for a job.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub(crate) struct PromptPart {
    pub name: String,
    pub author: String,
    pub start: u64,
    pub end: u64,
}

/// The optional fields of a call, beside or instead of its free-text task. Each holds only what
/// the caller wrote: an absent one means "none supplied", never "none exist".
#[derive(Clone, Default, Deserialize, Serialize)]
pub struct Brief {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goal: Option<String>,
    /// What is already decided, rejected alternatives included.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub decided: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limits: Option<String>,
    #[serde(default, rename = "where", skip_serializing_if = "Option::is_none")]
    pub location: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub done: Option<String>,
}

impl Brief {
    /// Whether the call supplied a goal that says something.
    pub fn has_goal(&self) -> bool {
        supplied(&self.goal).is_some()
    }

    pub fn is_empty(&self) -> bool {
        self.sections().is_empty()
    }

    /// The task the agent gets: the free text as written, then one section per supplied field.
    /// With no field supplied it is the free text, byte for byte.
    pub fn prompt<'a>(&self, task: &'a str) -> Cow<'a, str> {
        let sections = self.sections();
        if sections.is_empty() {
            Cow::Borrowed(task)
        } else if task.is_empty() {
            Cow::Owned(sections.join("\n"))
        } else {
            Cow::Owned(format!("{task}\n\n{}", sections.join("\n")))
        }
    }

    pub(crate) fn prompt_parts(&self, final_prompt: &str) -> Vec<PromptPart> {
        let sections = self.sections();
        if sections.is_empty() {
            return vec![PromptPart {
                name: "task".into(),
                author: "caller".into(),
                start: 0,
                end: final_prompt.len() as u64,
            }];
        }

        let names = [
            supplied(&self.goal).map(|_| "goal"),
            (!self
                .decided
                .iter()
                .filter(|item| !item.trim().is_empty())
                .collect::<Vec<_>>()
                .is_empty())
            .then_some("decided"),
            supplied(&self.limits).map(|_| "limits"),
            supplied(&self.location).map(|_| "where"),
            supplied(&self.done).map(|_| "done"),
        ];
        let names = names.into_iter().flatten().collect::<Vec<_>>();

        let suffix = sections.join("\n");
        let (free_len, separated) = if final_prompt == suffix {
            (0usize, false)
        } else if let Some(free) = final_prompt.strip_suffix(&format!("\n\n{suffix}")) {
            (free.len(), true)
        } else {
            (0usize, false)
        };

        let mut result = Vec::new();
        if separated {
            if free_len > 0 {
                result.push(PromptPart {
                    name: "task".into(),
                    author: "caller".into(),
                    start: 0,
                    end: free_len as u64,
                });
            }
        } else if final_prompt != suffix {
            result.push(PromptPart {
                name: "task".into(),
                author: "caller".into(),
                start: 0,
                end: 0,
            });
            result.last_mut().unwrap().end = final_prompt.len() as u64;
        }

        let mut current = free_len;
        for (index, (name, text)) in names.into_iter().zip(sections).enumerate() {
            let start = current;
            let separator = if index == 0 && separated {
                2
            } else if index > 0 {
                1
            } else {
                0
            };
            let end = start + separator + text.len();
            result.push(PromptPart {
                name: format!("brief_{name}"),
                author: "caller".into(),
                start: start as u64,
                end: end as u64,
            });
            current = end;
        }
        result
    }

    fn sections(&self) -> Vec<String> {
        let decided: String = self
            .decided
            .iter()
            .filter(|item| !item.trim().is_empty())
            .map(|item| format!("\n- {item}"))
            .collect();
        [
            supplied(&self.goal).map(|text| format!("Goal: {text}")),
            (!decided.is_empty()).then(|| format!("Decided:{decided}")),
            supplied(&self.limits).map(|text| format!("Limits: {text}")),
            supplied(&self.location).map(|text| format!("Where: {text}")),
            supplied(&self.done).map(|text| format!("Done when: {text}")),
        ]
        .into_iter()
        .flatten()
        .collect()
    }
}

/// A blank field counts as not supplied.
fn supplied(field: &Option<String>) -> Option<&str> {
    field.as_deref().filter(|text| !text.trim().is_empty())
}

#[derive(Default)]
pub struct Submission {
    /// The call's optional fields; the task already carries their text.
    pub brief: Brief,
    pub plan_task: Option<TaskRef>,
    pub outside_plan_reason: Option<String>,
    pub model_reason: Option<String>,
    /// The reasons that took the call above a limit, by kind.
    pub above_default_reasons: BTreeMap<String, String>,
    pub warnings: Vec<String>,
    pub paths: Vec<String>,
    /// The file access the call declared (#227), already validated against the workspace.
    pub access: Option<JobAccess>,
    pub max_unread: Option<usize>,
    pub decision: Option<Value>,
    /// What a senior call declared about its shell use (#247).
    pub shell: crate::expected_shell::ShellDeclaration,
    /// A read-only call that keeps its chair for follow-up turns (#249): the conversation the
    /// job opens when its first turn finishes `done`.
    pub conversation: Option<Conversation>,
    /// The leader waits for this job in the submitting process and can do nothing else
    /// meanwhile (#359): a wait for a chair that only the leader can free ends with an error.
    pub leader_waits: bool,
    /// The call is a turn of a meeting guest (#319).
    pub meeting_guest: bool,
}

pub(super) struct PlanLink {
    _lock: File,
    plan: Plan,
    task_index: usize,
}

impl PlanLink {
    fn save(mut self, room: &Path, job: &Job) -> Result<()> {
        let task = &mut self.plan.tasks[self.task_index];
        task.job = Some(job.id.clone());
        task.dispatched_agent =
            (task.agent.as_deref() != Some(job.agent.as_str())).then(|| job.agent.clone());
        task.error = None;
        self.plan.save(room)?;
        Ok(())
    }
}

pub(super) fn handoff_path(room: &Path, id: &str, extension: &str) -> PathBuf {
    room.join("deliverables")
        .join("handoff")
        .join(format!("{id}.{extension}"))
}

pub(super) fn handoff_result(jobs_dir: &Path, id: &str) -> PathBuf {
    jobs_dir
        .with_file_name("deliverables")
        .join("handoff")
        .join(format!("{id}.result.md"))
}

pub(super) fn handoff_finished(path: &Path, started: DateTime<Utc>) -> Option<DateTime<Utc>> {
    let meta = path.symlink_metadata().ok()?;
    if !meta.is_file() {
        return None;
    }
    Some(DateTime::<Utc>::from(meta.modified().ok()?).max(started))
}

pub(super) fn read_handoff_reply(path: &Path) -> Result<String> {
    ensure!(
        path.symlink_metadata()?.is_file(),
        "handoff reply must be a regular file"
    );
    let mut file = roomia_platform::fs::open_nofollow(path, OpenOptions::new().read(true))?;
    ensure!(
        file.metadata()?.is_file(),
        "handoff reply must be a regular file"
    );
    let mut reply = String::new();
    file.read_to_string(&mut reply)?;
    Ok(reply)
}

/// Starts `roomia vault garden --auto` detached after a landing queued vault work (issue 184).
/// The pass decides by itself whether anything runs — the day's tokens, the free chairs, its
/// own lock — and the landing never waits on it: a spawn failure only warns.
pub(super) fn kick_auto_garden(room: &Path) {
    let Some(runner) = runner_path(env::current_exe().ok().as_deref(), env::var_os("PATH")) else {
        return;
    };
    let log = || {
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(room.join("vault-garden-auto.log"))
            .map(Stdio::from)
            .unwrap_or_else(|_| Stdio::null())
    };
    let mut command = Command::new(runner);
    command
        .arg("--room")
        .arg(room)
        .args(["vault", "garden", "--auto"])
        .stdin(Stdio::null())
        .stdout(log())
        .stderr(log());
    roomia_platform::process::detach_background(&mut command);
    if let Err(error) = command.spawn() {
        eprintln!("Warning: could not start the auto garden after a landing: {error:#}");
    }
}

/// Starts `roomia vault explain --auto` detached after a landing queued changed wiki parts.
/// The landing never waits on it and never fails when it cannot run.
pub(super) fn kick_auto_wiki(room: &Path) {
    let Some(runner) = runner_path(env::current_exe().ok().as_deref(), env::var_os("PATH")) else {
        return;
    };
    let log = || {
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(room.join("vault-wiki-auto.log"))
            .map(Stdio::from)
            .unwrap_or_else(|_| Stdio::null())
    };
    let mut command = Command::new(runner);
    command
        .arg("--room")
        .arg(room)
        .args(["vault", "explain", "--auto"])
        .stdin(Stdio::null())
        .stdout(log())
        .stderr(log());
    roomia_platform::process::detach_background(&mut command);
    if let Err(error) = command.spawn() {
        eprintln!("Warning: could not start the wiki refresh after a landing: {error:#}");
    }
}

/// `roomia job-run ID` in a session of its own, with its errors in the job log. The runner and
/// what it starts run at low priority (issue 431).
pub(super) fn runner_command(runner: &Path, room: &Room, id: &str, log: File) -> Result<Command> {
    let mut command = Command::new(runner);
    command
        .arg("--room")
        .arg(room.path())
        .args(["job-run", id])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(log);
    roomia_platform::process::detach_background(&mut command);
    Ok(command)
}

/// Reaps the runner of job `id` in the background. One that did not end well is recorded for
/// the recovery of its merge queue entry: only its parent learns of a `SIGKILL`.
fn reap(mut child: Child, room: PathBuf, id: String) {
    thread::spawn(move || {
        let pid = child.id();
        if let Ok(status) = child.wait()
            && !status.success()
        {
            let why = format!("ended with {status}, seen by its parent");
            crate::merge_queue::note_runner_end(&room, &id, pid, &why);
        }
    });
}

/// A runner no saved record names yet. Dropping it kills and reaps the process. It also holds
/// the room and the id of the job it runs.
pub(super) struct SpawnedRunner(
    pub(super) Option<Child>,
    pub(super) PathBuf,
    pub(super) String,
);

impl SpawnedRunner {
    pub(super) fn id(&self) -> u32 {
        self.0.as_ref().map_or(0, Child::id)
    }

    /// Lets the runner work on its own. Call it once the record names the runner.
    pub(super) fn release(mut self) {
        if let Some(child) = self.0.take() {
            reap(child, self.1.clone(), self.2.clone());
        }
    }
}

impl Drop for SpawnedRunner {
    fn drop(&mut self) {
        if let Some(child) = &mut self.0 {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// The roomia program to run again. `current_exe` ends in ` (deleted)` once the binary has been
/// replaced; the file now at that path is used, else `roomia` on `path`.
#[doc(hidden)]
pub fn runner_path(current: Option<&Path>, path: Option<OsString>) -> Option<PathBuf> {
    let executable = |path: &Path| {
        path.metadata()
            .is_ok_and(|meta| roomia_platform::fs::is_executable(path, &meta))
    };
    if let Some(current) = current {
        let current = current.as_os_str();
        let bytes = roomia_platform::fs::os_str_to_bytes(current);
        let real = match bytes.strip_suffix(b" (deleted)") {
            Some(real) => roomia_platform::fs::path_from_bytes(real).into_owned(),
            None => PathBuf::from(current),
        };
        let real = real.as_path();
        if executable(real) {
            return Some(real.to_owned());
        }
    }
    // Only absolute folders: a relative one would be looked up from wherever roomia runs, which
    // can be a checkout an agent writes.
    env::split_paths(&path?)
        .filter(|dir| dir.is_absolute())
        .find_map(|dir| roomia_platform::fs::program_in(&dir, "roomia".as_ref()))
}

impl Jobs {
    pub(crate) fn recorded_prompt_parts(&self, id: &str) -> Result<Option<Vec<PromptPart>>> {
        Ok(self.read(id)?.prompt_parts)
    }

    pub(crate) fn prompt_parts(&self, id: &str, final_prompt: &str) -> Result<Vec<PromptPart>> {
        let job = self.read(id)?;
        Ok(job.brief.prompt_parts(final_prompt))
    }

    pub(crate) fn record_prompt_parts(&self, id: &str, parts: Vec<PromptPart>) -> Result<()> {
        let _lock = self.lock()?;
        let mut job = self.read(id)?;
        job.prompt_parts = Some(parts);
        self.save(&job)
    }

    pub fn gemini_handoff(&self, room: &Room, task: &str) -> Result<String> {
        ensure!(!task.trim().is_empty(), "handoff task must not be empty");
        let _lock = self.lock()?;
        let started = Utc::now();
        let seed = RandomState::new().hash_one(started) as u32 % ID_SPACE;
        let (id, _log) = self.reserve_id(seed)?;
        let path = handoff_path(room.path(), &id, "md");
        let result = handoff_path(room.path(), &id, "result.md");
        fs::create_dir_all(path.parent().context("missing handoff directory")?)?;
        let instruction = format!("Do the task in {}.", serde_json::to_string(&path)?);
        atomic_write(
            &path,
            format!(
                "# Gemini handoff {id}\n\nWrite the result to `{}`.\n\n## Task\n\n{task}\n",
                result.display()
            )
            .as_bytes(),
        )?;
        self.save(&Job {
            id,
            chair: None,
            vacated_chairs: BTreeMap::new(),
            yielded_chair: None,
            wants_chair_since: None,
            uncapped: false,
            memory_ceiling: BTreeMap::new(),
            stopping: false,
            stale: false,
            agent: "agy".into(),
            account: None,
            config_dir: None,
            role: None,
            model: None,
            effort: None,
            estimate: None,
            timeout_seconds: None,
            hard_timeout_seconds: None,
            seen_at: None,
            background: Some(true),
            dismissed: None,
            chair_freed: None,
            task: task.into(),
            brief: Brief::default(),
            prompt_parts: None,
            started,
            finished: None,
            status: Status::Handoff,
            phase: None,
            waiting_on: None,
            pid: 0,
            session: None,
            session_at: None,
            changes: None,
            workspace_warning: None,
            partial_work: false,
            limit_hit: false,
            violation: None,
            error: None,
            warnings: Vec::new(),
            birth: None,
            boot: None,
            handoff: true,
            plan: None,
            plan_id: None,
            plan_task: None,
            outside_plan_reason: None,
            outside_ack: None,
            model_reason: None,
            above_default_reasons: BTreeMap::new(),
            role_approval: None,
            parent_session: None,
            paths: Vec::new(),
            access: None,
            file_wait: None,
            isolated: false,
            vault: None,
            result: None,
            overrun: None,
            decision: None,
            quota_attempts: Vec::new(),
            continues: false,
            fresh_session: None,
            reviews: Vec::new(),
            marks: Default::default(),
            shown: None,
            merge: None,
            merge_started: None,
            merge_seconds: None,
            fix_rounds: None,
            repair: None,
            stages: StageTimes::called(started),
            provisional: None,
            merge_retried: false,
            merge_alone: false,
            meeting_guest: false,
            stop: None,
            work: None,
            from_saved: None,
            chain: Vec::new(),
            parents: Vec::new(),
            parent_wait: None,
            expected_shell: Vec::new(),
            shell_free: None,
            role_downgraded: None,
            shell_undeclared: None,
            shell_deviations: None,
            shell_seen: false,
            fix_head: None,
            review_reason: None,
            auto_review: None,
            leader_asked: None,
            conversation: None,
            conversation_end: None,
            worker: None,
            leader_call: None,
            reverts: None,
            reverts_only: Vec::new(),
            reverted_by: None,
        })?;
        Ok(instruction)
    }

    // Take the plan lock under the jobs lock and hold both through job creation.
    pub(super) fn plan_link(&self, room: &Path, link: &TaskRef) -> Result<PlanLink> {
        let lock = Plan::lock(room)?;
        let plan = Plan::load(room, &link.id)?;
        let task_index = plan
            .tasks
            .iter()
            .position(|task| task.n == link.task)
            .with_context(|| format!("plan {} has no task {}", link.id, link.task))?;
        let task = &plan.tasks[task_index];
        if let Some(job) = &task.job {
            bail!("plan {} task {} already has job {job}", link.id, link.task);
        }
        let now = Utc::now();
        for n in &task.after {
            let landed = plan
                .tasks
                .iter()
                .find(|task| task.n == *n)
                .and_then(|task| task.job.as_deref())
                .and_then(|id| self.projected(id, now).ok())
                .is_some_and(|job| {
                    job.status == Status::Done && (job.merge.is_none() || job.merge_landed())
                });
            ensure!(
                landed,
                "plan {} task {} is waiting for task {n} to land",
                link.id,
                link.task
            );
        }
        Ok(PlanLink {
            _lock: lock,
            plan,
            task_index,
        })
    }

    pub(super) fn apply_submission(job: &mut Job, submission: Submission, link: Option<&PlanLink>) {
        job.brief = submission.brief;
        job.paths = submission.paths;
        job.access = submission.access;
        job.decision = submission.decision;
        job.outside_plan_reason = submission.outside_plan_reason;
        job.model_reason = submission.model_reason;
        job.above_default_reasons = submission.above_default_reasons;
        job.warnings = submission.warnings;
        job.expected_shell = submission.shell.expected_shell;
        job.shell_free = submission.shell.shell_free;
        job.conversation = submission.conversation;
        job.meeting_guest |= submission.meeting_guest;
        job.leader_call = submission.leader_waits.then(this_process);
        job.role_downgraded = submission.shell.role_downgraded;
        job.shell_undeclared = submission.shell.shell_undeclared;
        if let Some(link) = link {
            let task = &link.plan.tasks[link.task_index];
            job.plan_id = Some(link.plan.id.clone());
            job.plan_task = Some(task.n);
            if job.paths.is_empty() {
                job.paths.clone_from(&task.paths);
            }
        }
    }

    pub(super) fn seat_submission(
        &self,
        room: &Path,
        job: &Job,
        capacity: usize,
        settings: &Settings,
        link: Option<PlanLink>,
    ) -> Result<Job> {
        self.save(job)?;
        self.schedule(capacity, settings)?;
        let job = self.read(&job.id)?;
        if let Some(link) = link {
            link.save(room, &job)?;
        }
        Ok(job)
    }

    pub fn start(
        &self,
        room: &Room,
        agent: &str,
        config: &Config,
        task: &str,
        plan: Value,
    ) -> Result<Value> {
        self.start_with(room, agent, config, task, plan, Submission::default())
    }

    pub(crate) fn submit_conversation_turn(
        &self,
        room: &Room,
        selector: &str,
        message: &str,
        strict: bool,
    ) -> Result<Value> {
        let _lock = self.lock()?;
        let job = self.prepare_conversation_turn(selector, message, strict)?;
        let job = self.launch_turn(room, job)?;
        let mut receipt = receipt(&job);
        receipt["conversation"] = json!(job.conversation);
        Ok(receipt)
    }

    /// Starts the runner of a prepared turn and saves `job` with it. Nothing is saved when the
    /// runner cannot start. The caller holds the jobs lock.
    pub(super) fn launch_turn(&self, room: &Room, mut job: Job) -> Result<Job> {
        let runner = runner_path(env::current_exe().ok().as_deref(), env::var_os("PATH"))
            .context("cannot find an executable roomia job runner")?;
        let log = roomia_platform::fs::open_private_append(&self.path(&job.id, "log")?, true)?;
        let mut command = runner_command(&runner, room, &job.id, log)?;
        let child = command
            .spawn()
            .context("could not start conversation runner")?;
        let runner = SpawnedRunner(Some(child), room.path().to_owned(), job.id.clone());
        job.pid = runner.id();
        job.stamp_process();
        self.save(&job)?;
        runner.release();
        Ok(job)
    }

    pub fn start_with(
        &self,
        room: &Room,
        agent: &str,
        config: &Config,
        task: &str,
        plan: Value,
        submission: Submission,
    ) -> Result<Value> {
        self.launch(room, agent, config, task, plan, submission, |_| Ok(()))
    }

    /// Starts the only job of edit request `request` of `meeting`, with the task and the files
    /// the request declared; those of `submission` are replaced. The request, its guest and the
    /// call are checked before any job exists. The meeting names the job before its runner
    /// starts, so a crash in between can leave it naming a job that never ran, but no request
    /// gets two jobs.
    #[allow(clippy::too_many_arguments)]
    pub fn start_meeting_edit(
        &self,
        room: &Room,
        meeting: &str,
        request: &str,
        agent: &str,
        config: &Config,
        plan: Value,
        mut submission: Submission,
    ) -> Result<Value> {
        let record = Meeting::load(room.path(), meeting)?;
        let (edit, guest) = record.ready_edit(room, request)?;
        let account = &guest.runs_on.account;
        ensure!(
            config.agent(agent) == account,
            "guest {} runs on {account}, not {}",
            guest.seat,
            config.agent(agent)
        );
        let role = guest
            .permissions(
                Agent::parse(agent)?,
                &Settings::load(room.path())?,
                &Policy::load(room)?,
            )?
            .role;
        ensure!(
            config.role.as_deref() == Some(role.name()),
            "a guest's edit runs as {role}"
        );
        ensure!(
            config.meeting_guest && !config.read_only && submission.conversation.is_none(),
            "a guest's edit needs a writing call with the meeting guest restrictions"
        );
        // The runner takes its calls from `plan`, not from `config`.
        let same_call = |attempt: &Value| {
            attempt["agent"].as_str() == Some(agent)
                && attempt["instance"].as_str() == config.instance.as_deref()
                && attempt["role"].as_str() == Some(role.name())
                && attempt["meeting_guest"] == true
                && attempt["read_only"] != true
                && attempt["worktree"].as_bool() == config.worktree
        };
        ensure!(
            plan["attempts"]
                .as_array()
                .is_some_and(|attempts| attempts.len() == 1 && attempts.iter().all(same_call)),
            "the job plan of a guest's edit does not match its call"
        );
        ensure!(
            starts_isolated(room, agent, config, Some(&edit.access)),
            "guest {} needs an isolated checkout to edit files",
            guest.seat
        );
        submission.access = Some(edit.access.clone());
        submission.paths.clear();
        submission.meeting_guest = true;

        let mut claimed = None;
        let started = self.launch(room, agent, config, &edit.task, plan, submission, |id| {
            // Lock order: jobs, then meetings. No caller of `Meeting::update` takes the jobs lock.
            Meeting::update(room.path(), meeting, Utc::now(), |meeting| {
                meeting.claim_edit(room, request, id)
            })?;
            claimed = Some(id.to_owned());
            Ok(())
        });
        let error = match started {
            Ok(receipt) => return Ok(receipt),
            Err(error) => error,
        };
        if let Some(id) = claimed
            && let Err(release) = Meeting::update(room.path(), meeting, Utc::now(), |meeting| {
                meeting.release_edit(request, &id);
                Ok(())
            })
        {
            return Err(error.context(format!(
                "edit request {request:?} still names job {id}, which did not start: {release:#}"
            )));
        }
        Err(error)
    }

    /// `claim` gets the job's ID under the jobs lock, before its runner starts; an error from it
    /// starts nothing.
    #[allow(clippy::too_many_arguments)]
    fn launch(
        &self,
        room: &Room,
        agent: &str,
        config: &Config,
        task: &str,
        plan: Value,
        submission: Submission,
        claim: impl FnOnce(&str) -> Result<()>,
    ) -> Result<Value> {
        let capacity = RoomPolicy::load(room.path())?.chairs;
        let settings = Settings::load(room.path())?;
        let current = env::current_exe().ok();
        let runner = runner_path(current.as_deref(), env::var_os("PATH"))
            .context("cannot find an executable roomia job runner")?;
        // Read before the lock: it runs Git.
        let isolated = starts_isolated(room, agent, config, submission.access.as_ref());
        let _lock = self.lock()?;
        self.check_unread(submission.max_unread)?;
        let link = submission
            .plan_task
            .as_ref()
            .map(|link| self.plan_link(room.path(), link))
            .transpose()?;
        let (id, log) = self.reserve_id(job_seed())?;
        let mut command = runner_command(&runner, room, &id, log)?;
        claim(&id).map_err(|error| self.discard_start(&id, error))?;
        // The runner locks this file for its whole life, so any observer can tell a live runner
        // from a dead one even when it cannot see the runner's pid (another pid namespace).
        self.create_runner_lock(&id)
            .map_err(|error| self.discard_start(&id, error))?;
        let mut child = command
            .spawn()
            .context("could not start job runner")
            .map_err(|error| self.discard_start(&id, error))?;
        let mut job = Job::queued(id, agent, config, task, child.id());
        job.background = Some(true);
        job.isolated = isolated;
        job.plan = Some(plan);
        job.parent_session = non_empty(env::var(crate::leaders::RUN_VAR).ok());
        Self::apply_submission(&mut job, submission, link.as_ref());
        let job = match self.seat_submission(room.path(), &job, capacity, &settings, link) {
            Ok(job) => job,
            Err(error) => {
                // The child cannot enter its adapter while this room's jobs lock is held.
                // Reap it before unlinking so it cannot recreate the runner lock during startup.
                let _ = child.kill();
                let _ = child.wait();
                return Err(self.discard_start(&job.id, error));
            }
        };
        reap(child, room.path().to_owned(), job.id.clone());
        Ok(receipt(&job))
    }
}

/// What a call that does not wait for its job returns.
fn receipt(job: &Job) -> Value {
    let mut receipt = json!({"id": job.id, "chair": job.chair, "label": job.label(), "status": job.status, "agent": job.agent, "account": job.account, "role": job.role, "model": job.model, "effort": job.effort, "estimate": job.estimate});
    if let Some(access) = &job.access {
        receipt["access"] = json!(access);
    }
    if let Some(phase) = job.phase() {
        receipt["phase"] = phase.into();
    }
    receipt
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refused_meeting_edit_creates_no_job() -> Result<()> {
        use crate::meeting::{
            Actor, Guest, NewTurn, Seat, Setup, Speaker, TurnKind, edits::NewEdit,
        };

        let dir = tempfile::tempdir()?;
        let work = dir.path().join("work");
        fs::create_dir(&work)?;
        let room = Room::init_with_workspace(work.join(".roomia"), Some(&work))?;
        let now = Utc::now();
        let id = Meeting::create(room.path(), "Atlas", "Lock order", now)?
            .id()
            .to_owned();
        let seat = Seat {
            account: "codex".into(),
            model: None,
            effort: None,
        };
        Meeting::update(room.path(), &id, now, |meeting| {
            meeting.set_leader(seat.clone())?;
            meeting.set_setup(Setup {
                guests: vec![Guest {
                    seat: 1,
                    runs_on: seat,
                    role: "Editor".into(),
                    instructions: "Fix the typo.".into(),
                    can_edit: true,
                }],
                ..Setup::default()
            })?;
            meeting.start(Actor::Person, now)?;
            let turn = meeting.add_turn(
                NewTurn {
                    speaker: Speaker::Guest(1),
                    kind: TurnKind::Message,
                    text: "I can fix it.".into(),
                    job: None,
                    edited: false,
                },
                now,
            )?;
            let edit = NewEdit {
                seat: 1,
                turn,
                files: vec!["a.rs".into()],
                task: "Fix the typo.".into(),
            };
            meeting.request_edit(&room, "e", edit, now)
        })?;

        let jobs = Jobs::new(&room);
        let refusal = |request: &str, agent: &str| -> Result<String> {
            let error = jobs
                .start_meeting_edit(
                    &room,
                    &id,
                    request,
                    agent,
                    &Config::default(),
                    json!({"attempts": []}),
                    Submission::default(),
                )
                .unwrap_err();
            let created = fs::read_dir(&jobs.0).map_or(0, Iterator::count);
            assert_eq!(created, 0);
            assert_eq!(
                Meeting::load(room.path(), &id)?.edit_requests()[0].job,
                None
            );
            Ok(format!("{error:#}"))
        };
        assert!(refusal("other", "codex")?.contains("no edit request"));
        // Another account does not get the seat's permission to edit.
        assert!(refusal("e", "claude")?.contains("runs on codex"));
        // A call without the role and restrictions of a guest is refused too.
        refusal("e", "codex")?;

        // The runner must not get a shared checkout when the call asked for isolation.
        let config = Config {
            role: Some("junior".into()),
            meeting_guest: true,
            worktree: Some(true),
            ..Config::default()
        };
        let plan = json!({"attempts": [{
            "agent": "codex", "role": "junior", "meeting_guest": true, "worktree": false
        }]});
        let error = jobs
            .start_meeting_edit(
                &room,
                &id,
                "e",
                "codex",
                &config,
                plan,
                Submission::default(),
            )
            .unwrap_err();
        assert!(
            error.to_string().contains("does not match its call"),
            "{error}"
        );
        assert_eq!(
            Meeting::load(room.path(), &id)?.edit_requests()[0].job,
            None
        );

        let path = Meeting::path(room.path(), &id)?;
        let mut saved: Value = serde_json::from_slice(&fs::read(&path)?)?;
        saved["setup"]["guests"][0]["can_edit"] = false.into();
        fs::write(&path, serde_json::to_vec(&saved)?)?;
        assert!(refusal("e", "codex")?.contains("not allowed to edit"));
        Ok(())
    }

    #[test]
    fn a_brief_adds_only_what_the_call_supplied() {
        let task = "  Fix it.\nKeep the spacing.  \n";
        assert_eq!(Brief::default().prompt(task).as_bytes(), task.as_bytes());
        let blank = Brief {
            goal: Some(" ".into()),
            decided: vec![String::new()],
            done: Some("\n".into()),
            ..Brief::default()
        };
        assert!(blank.is_empty() && !blank.has_goal());
        assert_eq!(blank.prompt(task).as_bytes(), task.as_bytes());

        let brief = Brief {
            goal: Some("Cap the gates".into()),
            decided: vec!["Default 2".into(), "Rejected: a file lock".into()],
            limits: Some("No new files".into()),
            location: Some("merge_queue.rs".into()),
            done: Some("Zero is refused".into()),
        };
        let sections = "Goal: Cap the gates\nDecided:\n- Default 2\n- Rejected: a file lock\n\
                        Limits: No new files\nWhere: merge_queue.rs\nDone when: Zero is refused";
        assert_eq!(brief.prompt(""), sections);
        assert_eq!(
            brief.prompt("Free text"),
            format!("Free text\n\n{sections}")
        );
    }

    #[test]
    fn prompt_parts_partition_unicode_and_legacy_records() -> Result<()> {
        let brief = Brief {
            goal: Some("São Paulo".into()),
            decided: vec!["日本語".into()],
            limits: Some("No secrets".into()),
            ..Brief::default()
        };
        let task = "Tarefa — café";
        let final_prompt = brief.prompt(task);
        let parts = brief.prompt_parts(&final_prompt);
        let mut cursor = 0usize;
        for part in &parts {
            assert_eq!(part.start as usize, cursor, "{part:?}");
            assert!(part.end as usize <= final_prompt.len());
            cursor = part.end as usize;
        }
        assert_eq!(cursor, final_prompt.len());
        assert_eq!(
            &final_prompt.as_bytes()[parts[0].start as usize..parts[0].end as usize],
            "Tarefa — café".as_bytes()
        );

        let mut job = Job::running(
            "legacy".into(),
            "codex",
            &Config::default(),
            "legacy task",
            process::id(),
        );
        let mut value = serde_json::to_value(&job)?;
        value.as_object_mut().unwrap().remove("prompt_parts");
        let legacy: Job = serde_json::from_value(value)?;
        assert_eq!(legacy.task, "legacy task");
        assert!(legacy.prompt_parts.is_none());
        job.prompt_parts = Some(parts);
        let encoded = serde_json::to_string(&job)?;
        assert!(encoded.contains("\"prompt_parts\""));
        assert!(!encoded.contains("São Paulo"));
        Ok(())
    }

    #[test]
    fn a_handoff_without_a_reply_expires_after_its_ttl() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let jobs = Jobs::at(temp.path().join("jobs"));
        fs::create_dir_all(&jobs.0)?;
        let config = Config::default();
        for (id, age, expected) in [
            (
                "hand1",
                HANDOFF_TTL + chrono::TimeDelta::minutes(1),
                Status::Failed,
            ),
            (
                "hand2",
                HANDOFF_TTL - chrono::TimeDelta::minutes(1),
                Status::Handoff,
            ),
        ] {
            let mut job = Job::running(id.into(), "gemini", &config, "t", u32::MAX);
            job.status = Status::Handoff;
            job.handoff = true;
            job.chair = None;
            job.started = Utc::now() - age;
            jobs.save(&job)?;
            let snapshot = jobs.snapshot(Utc::now())?;
            let projected = snapshot
                .visible
                .iter()
                .chain(&snapshot.unread)
                .find(|job| job.id == id)
                .context("missing projection")?;
            assert_eq!(projected.status, expected, "{id}");
            jobs.reconcile()?;
            assert_eq!(jobs.read(id)?.status, expected, "{id}");
        }
        let expired = jobs.read("hand1")?;
        assert!(
            expired
                .error
                .as_deref()
                .is_some_and(|e| e.contains("expired"))
        );
        assert!(expired.finished.is_some());
        Ok(())
    }
}
