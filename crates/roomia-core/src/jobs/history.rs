use super::*;
use crate::thread::{Thread, ThreadId};

pub struct SessionJob {
    pub id: String,
    pub agent: String,
    pub account: Option<String>,
    pub config_dir: Option<PathBuf>,
    pub session: String,
    pub label: String,
}

/// The agent, model and effort of an earlier job ([`Jobs::model_of`]).
#[derive(Clone, Debug, PartialEq)]
pub struct JobModel {
    pub id: String,
    pub agent: String,
    pub model: String,
    pub effort: Option<Effort>,
}

fn session_owner(mut job: Job, cost_account: Option<&str>) -> Job {
    if job.account.is_none()
        && let Some(account) = job
            .result
            .as_ref()
            .and_then(|result| result["account"].as_str())
            .or(cost_account)
            .or_else(|| {
                job.plan
                    .as_ref()
                    .and_then(|plan| plan["attempts"][0]["account"].as_str())
            })
    {
        job.agent = account.to_owned();
        job.account = Some(account.to_owned());
    }
    job
}

impl Jobs {
    /// When each job of the room at `room` ran and the agent and accounts it named, to tell job
    /// spend from spend without a job (`crate::spend`). The span covers the job and its quota
    /// attempts (`finish` moves `started` by the merge wait); a job with no finish ends at its
    /// hard timeout, as in `quota_history`.
    pub fn spans_at(room: &Path) -> Result<Vec<crate::spend::JobSpan>> {
        Ok(Self::at(room.join("jobs"))
            .records_cached()?
            .into_iter()
            .map(|job| {
                let mut names = vec![job.agent.clone()];
                names.extend(job.account.clone());
                names.extend(
                    job.quota_attempts
                        .iter()
                        .map(|attempt| attempt.account().to_owned()),
                );
                let started = job
                    .quota_attempts
                    .iter()
                    .map(|attempt| attempt.started)
                    .chain([job.started])
                    .min()
                    .unwrap_or(job.started);
                let finished = if job.status.seated() || job.status == Status::Queued {
                    None
                } else {
                    job.quota_attempts
                        .iter()
                        .filter_map(|attempt| attempt.finished)
                        .chain(job.finished)
                        .max()
                        .or_else(|| {
                            started.checked_add_signed(chrono::TimeDelta::seconds(
                                job.hard_timeout_seconds
                                    .unwrap_or(
                                        crate::call_policy::DEFAULT_HARD_TIMEOUT.as_secs_f64(),
                                    )
                                    .ceil()
                                    .clamp(0.0, i32::MAX as f64)
                                    as i64,
                            ))
                        })
                };
                crate::spend::JobSpan {
                    names,
                    started,
                    finished,
                }
            })
            .collect())
    }

    pub fn quota_history(&self) -> Result<crate::action_cost::QuotaHistory> {
        let attempts = self.records()?.into_iter().flat_map(|job| {
            job.quota_attempts.into_iter().map(move |mut attempt| {
                // A runner can die before writing the final reading. Bound the
                // possible overlap by its finish time or the adapter's hard timeout.
                if attempt.finished.is_none() {
                    attempt.finished = job.finished.or_else(|| {
                        attempt
                            .started
                            .checked_add_signed(chrono::TimeDelta::seconds(
                                job.hard_timeout_seconds
                                    .unwrap_or(
                                        crate::call_policy::DEFAULT_HARD_TIMEOUT.as_secs_f64(),
                                    )
                                    .ceil()
                                    .clamp(0.0, i32::MAX as f64)
                                    as i64,
                            ))
                    });
                }
                attempt
            })
        });
        Ok(crate::action_cost::QuotaHistory::new(attempts.collect()))
    }

    pub(crate) fn record_quota_attempt(
        &self,
        id: &str,
        attempt: crate::action_cost::QuotaAttempt,
    ) -> Result<()> {
        let _lock = self.lock()?;
        let mut job = self.read(id)?;
        if let Some(last) = job.quota_attempts.last_mut()
            && last.started == attempt.started
        {
            *last = attempt;
        } else {
            job.quota_attempts.push(attempt);
        }
        self.save(&job)
    }

    pub fn session_job_with_costs(
        &self,
        prefix: &str,
        agent: Option<&str>,
        costs: &[crate::room::CostEntry],
    ) -> Result<SessionJob> {
        let id = self.resolve_id(prefix)?;
        let account = costs
            .iter()
            .rev()
            .find(|entry| entry.job.as_deref() == Some(&id))
            .and_then(|entry| entry.account.as_deref());
        let job = session_owner(self.read(&id)?, account);
        let label = job.label();
        if let Some(agent) = agent {
            ensure!(
                job.agent == agent,
                "{label} belongs to {}, expected {agent}",
                job.agent
            );
        }
        let session = job
            .session
            .with_context(|| format!("{label} has no session"))?;
        Ok(SessionJob {
            id: job.id,
            agent: job.agent,
            account: job.account,
            config_dir: job.config_dir,
            session,
            label,
        })
    }

    /// Every job of the selected job's exact session up to and including it, oldest first
    /// ([`Jobs::session_jobs`]).
    pub(crate) fn session_history(
        &self,
        room: &Room,
        selector: &str,
    ) -> Result<Vec<crate::view::HistoryEntry>> {
        self.session_jobs(room, selector, false)
    }

    /// The whole exact session of the selected job, later jobs included, with the saved
    /// threads named by its jobs. A thread is found only by the id of a job of the session,
    /// never by matching turns or text. Read-only, like [`Jobs::session_jobs`].
    pub(crate) fn session_thread(
        &self,
        room: &Room,
        selector: &str,
    ) -> Result<crate::view::SessionThread> {
        let jobs = self.session_jobs(room, selector, true)?;
        let mut threads = Vec::new();
        for job in &jobs {
            // A job id that is no valid thread id cannot have a thread.
            let Ok(id) = ThreadId::new(job.job_id.as_str()) else {
                continue;
            };
            threads.extend(Thread::load(room.path(), &id)?);
        }
        Ok(crate::view::SessionThread { jobs, threads })
    }

    /// The jobs of the selected job's exact session, oldest first: same agent, account
    /// (resolved as [`session_owner`] does), configuration directory and a non-empty session
    /// id. Jobs after the selected one are kept only with `later`. A job with no session
    /// returns only itself. Read-only: takes no lock and touches no unread state.
    fn session_jobs(
        &self,
        room: &Room,
        selector: &str,
        later: bool,
    ) -> Result<Vec<crate::view::HistoryEntry>> {
        let costs = room.costs().unwrap_or_default();
        let mut accounts: HashMap<&str, &str> = HashMap::new();
        for entry in &costs {
            if let (Some(job), Some(account)) = (entry.job.as_deref(), entry.account.as_deref()) {
                accounts.insert(job, account);
            }
        }
        let owned = |job: Job| {
            let account = accounts.get(job.id.as_str()).copied();
            session_owner(job, account)
        };
        let id = self.resolve_id(selector)?;
        let selected = owned(self.read(&id)?);
        let key = |job: &Job| {
            let session = job
                .session
                .as_deref()
                .filter(|session| !session.is_empty())?;
            Some((
                job.agent.clone(),
                job.account.clone().unwrap_or_else(|| job.agent.clone()),
                job.config_dir.clone(),
                session.to_owned(),
            ))
        };
        let mut chain = match key(&selected) {
            Some(wanted) => self
                .records()?
                .into_iter()
                .map(owned)
                .filter(|job| {
                    key(job).as_ref() == Some(&wanted)
                        && (later || (job.started, &job.id) <= (selected.started, &selected.id))
                })
                .collect(),
            None => vec![selected],
        };
        chain.sort_by(|a, b| a.started.cmp(&b.started).then_with(|| a.id.cmp(&b.id)));
        chain
            .into_iter()
            .map(|job| {
                let mut usage = Usage::default();
                for entry in costs
                    .iter()
                    .filter(|entry| entry.job.as_deref() == Some(&job.id))
                {
                    usage.add(entry.usage());
                }
                let revisions = job
                    .reviews
                    .iter()
                    .filter_map(|review| review.verdict.as_ref())
                    .filter(|verdict| verdict.action == ReviewAction::SentBack)
                    .map(|verdict| crate::view::Revision {
                        at: verdict.at,
                        at_offset: verdict.log_offset,
                        reason: verdict.reason.clone(),
                    })
                    .collect();
                Ok(crate::view::HistoryEntry {
                    log_path: self.path(&job.id, "log")?,
                    started: job.started,
                    finished: job.finished,
                    task: job.task,
                    job_id: job.id,
                    usage,
                    revisions,
                })
            })
            .collect()
    }

    /// The file access the job `prefix` declared, for a call that continues it or starts from
    /// its saved work (#227). `None` when there is no such job or it declared nothing.
    pub fn declared_access(&self, prefix: &str) -> Option<JobAccess> {
        let id = self.resolve_id(prefix).ok()?;
        self.read(&id).ok()?.access
    }

    /// What the job `prefix` ran on, for a call that continues it or starts from its saved work.
    /// `None` when there is no such job or its model is not known.
    pub fn model_of(&self, prefix: &str) -> Option<JobModel> {
        let id = self.resolve_id(prefix).ok()?;
        let job = self.read(&id).ok()?;
        Some(JobModel {
            id,
            agent: job.agent,
            model: job.model?,
            effort: job.effort,
        })
    }

    /// Pin the same job for the session lookup and the guest restrictions. If the exact
    /// record exists but cannot be read, do not interpret its ID as another job's prefix.
    pub(crate) fn inherit_guest_restrictions(&self, config: &mut Config) -> Result<()> {
        if let Continue::Job(id) = &mut config.sessions.continuation {
            if !self.path(id, "json")?.try_exists()? {
                *id = self.resolve_id(id)?;
            }
            config.meeting_guest |= self.read(id)?.meeting_guest;
        }
        Ok(())
    }

    pub(crate) fn conflict_author(&self, id: &str) -> Result<(String, Config)> {
        let job = self.read(id)?;
        Ok((
            job.agent,
            Config {
                role: job.role,
                model: job.model,
                effort: job.effort,
                // The checkout's starting point does not lift the job's guest restrictions.
                meeting_guest: job.meeting_guest,
                // The session is in the folder the job ran with, also when the worker login was
                // signed in since.
                worker: Some(job.worker.unwrap_or_default()),
                ..Config::default()
            },
        ))
    }

    /// Whether job `id` ran above its agent's highest role with an approval or a written reason
    /// given for the role, model and account of `config`.
    pub(crate) fn role_approval_covers(
        &self,
        id: &str,
        adapter: &str,
        config: &Config,
    ) -> Result<bool> {
        Ok(self.read(id)?.role_approval == Some(RoleApproval::of(adapter, config)))
    }

    /// The worker login folder the CLI saved `session` in, from the newest job that ran it.
    /// `None` is the account's own folder.
    pub fn session_login(&self, session: &str) -> Result<Option<PathBuf>> {
        let mut newest = None;
        for id in self.ids()? {
            let Some(job) = self.scanned(&id) else {
                continue;
            };
            if job.session.as_deref() != Some(session) {
                continue;
            }
            let time = job.session_at.or(job.finished).unwrap_or(job.started);
            if newest.as_ref().is_none_or(|(prev, _)| time > *prev) {
                newest = Some((time, job.worker.and_then(|worker| worker.login)));
            }
        }
        Ok(newest.and_then(|(_, login)| login))
    }

    pub(crate) fn wait_for_workspace(&self, id: &str, holder: &str) -> Result<()> {
        let _lock = self.lock()?;
        let mut job = self.read(id)?;
        ensure!(job.status.seated(), "job cancelled");
        job.status = Status::Waiting;
        job.waiting_on = Some(holder.into());
        self.save(&job)
    }

    pub(crate) fn start_workspace_run(&self, id: &str) -> Result<()> {
        let _lock = self.lock()?;
        let mut job = self.read(id)?;
        ensure!(job.status.seated(), "job cancelled");
        let now = Utc::now();
        job.status = Status::Running;
        job.waiting_on = None;
        job.started = now;
        job.stages.record_agent_started(now);
        self.save(&job)
    }

    pub(crate) fn workspace_label(&self, id: &str, room: &Room) -> Option<String> {
        let job = self.read(id).ok()?;
        let chair = job.chair?;
        Some(format!(
            "chair {chair} in {} ({})",
            room.path().display(),
            job.agent
        ))
    }

    pub(crate) fn latest_session(
        &self,
        agent: &str,
        account: Option<&str>,
        dir: Option<&Path>,
        costs: &[crate::room::CostEntry],
    ) -> Result<Option<(DateTime<Utc>, String)>> {
        let accounts: HashMap<_, _> = costs
            .iter()
            .filter_map(|entry| Some((entry.job.as_deref()?, entry.account.as_deref()?)))
            .collect();
        let mut latest = None;
        for id in self.ids()? {
            let Some(job) = self.scanned(&id) else {
                continue;
            };
            let job = session_owner(job, accounts.get(id.as_str()).copied());
            if job.agent == agent
                && job.account.as_deref().unwrap_or(agent) == account.unwrap_or(agent)
                && job
                    .config_dir
                    .as_deref()
                    .is_none_or(|recorded| Some(recorded) == dir)
                && let Some(session) = job.session
            {
                let time = job.session_at.or(job.finished).unwrap_or(job.started);
                if latest.as_ref().is_none_or(|(prev, _)| time > *prev) {
                    latest = Some((time, session));
                }
            }
        }
        Ok(latest)
    }

    pub(crate) fn cost_matches_account(&self, id: Option<&str>, dir: Option<&Path>) -> bool {
        id.and_then(|id| self.read(id).ok())
            .and_then(|job| job.config_dir)
            .is_none_or(|recorded| Some(recorded.as_path()) == dir)
    }

    /// Saves the session id the moment the CLI reports it (before the call ends).
    pub(crate) fn record_session(&self, id: &str, session: &str) -> Result<()> {
        let _lock = self.lock()?;
        let mut job = self.read(id)?;
        if job.session.as_deref() != Some(session) {
            job.session = Some(session.into());
            job.session_at = Some(Utc::now());
            self.save(&job)?;
        }
        Ok(())
    }

    pub(crate) fn record_call(
        &self,
        id: &str,
        session: Option<&str>,
        changes: Option<String>,
        workspace_warning: Option<String>,
        violation: Option<String>,
    ) -> Result<()> {
        let _lock = self.lock()?;
        let mut job = self.read(id)?;
        if let Some(session) = session {
            job.session = Some(session.into());
            job.session_at = Some(Utc::now());
        }
        job.changes = changes;
        job.workspace_warning = workspace_warning;
        job.violation = violation;
        job.stages.record_agent_finished(Utc::now());
        self.save(&job)
    }

    pub(crate) fn save_reply(&self, id: &str, text: &str) -> Result<()> {
        atomic_write_private(&self.path(id, "md")?, text.as_bytes())?;
        // Best effort: what the agent used, for the memory its next job reserves.
        let mut peak_mb = None;
        update_cli(|cli| peak_mb = cli.peak_mb.take());
        if let (Some(peak_mb), Some(room), Ok(job)) = (peak_mb, self.0.parent(), self.read(id)) {
            let _ = crate::admission_costs::record_agent(room, &job.agent, peak_mb);
        }
        let _lock = self.lock()?;
        if let Ok(mut job) = self.read(id)
            && job.stages.record_agent_finished(Utc::now())
        {
            self.save(&job)?;
        }
        Ok(())
    }

    /// Keeps what the agent left when it stopped, sealed as `commit` on `base`, for the leader
    /// to read before the merge queue tests it (#350 slice 1b). The job's status and
    /// read state do not change.
    pub(crate) fn record_provisional(
        &self,
        id: &str,
        reply: &str,
        base: &str,
        commit: &str,
        diff: &str,
    ) -> Result<()> {
        let _lock = self.lock()?;
        let mut job = self.read(id)?;
        if !job.status.seated() || job.stopping {
            return Ok(());
        }
        // Copies: a fix round replaces `ID.md` before its changes are sealed.
        atomic_write_private(&self.path(id, "provisional.md")?, reply.as_bytes())?;
        atomic_write_private(&self.path(id, "provisional.diff")?, diff.as_bytes())?;
        let now = Utc::now();
        job.stages.record_commit_sealed(now);
        job.provisional = Some(Provisional {
            at: now,
            base: base.into(),
            commit: commit.into(),
        });
        self.save(&job)
    }

    /// The provisional result of `job`, in place of a result it does not have yet.
    pub(super) fn provisional_result(&self, job: &Job) -> Result<Option<Value>> {
        let Some(provisional) = job.readable_provisional() else {
            return Ok(None);
        };
        let read = |extension: &str| -> Result<String> {
            let path = self.path(&job.id, extension)?;
            fs::read_to_string(&path).with_context(|| format!("could not read {}", path.display()))
        };
        let mut result = json!({
            "id": job.id,
            "chair": job.chair,
            "label": job.label(),
            "agent": job.agent,
            "account": job.account.as_deref().unwrap_or(&job.agent),
            "provisional": true,
            "status": job.status,
            "phase": job.phase(),
            "base": provisional.base,
            "commit": provisional.commit,
            "at": provisional.at,
            "note": PROVISIONAL_NOTE,
            "text": read("provisional.md")?,
            "diff": read("provisional.diff")?,
        });
        if !job.warnings.is_empty() {
            result["warnings"] = json!(job.warnings);
        }
        Ok(Some(result))
    }

    /// The workspace paths the job's call declared (`paths` or its plan task's), used to
    /// scope the worktree auto-commit. Empty when the job record is gone or declares none.
    pub(crate) fn declared_paths(&self, id: &str) -> Vec<String> {
        self.read(id).map(|job| job.paths).unwrap_or_default()
    }

    /// Adds a line to the job's workspace changes, so a job whose only output is a file Git
    /// does not track still counts as having changed files.
    pub(crate) fn add_changes(&self, id: &str, line: &str) -> Result<()> {
        let _lock = self.lock()?;
        let mut job = self.read(id)?;
        let changes = job.changes.get_or_insert_default();
        if !changes.is_empty() {
            changes.push('\n');
        }
        changes.push_str(line);
        self.save(&job)
    }

    pub(crate) fn record_workspace_warning(&self, id: &str, warning: Option<String>) -> Result<()> {
        let _lock = self.lock()?;
        let mut job = self.read(id)?;
        job.workspace_warning = warning;
        self.save(&job)
    }

    pub fn append_warning(&self, id: &str, warning: String) -> Result<()> {
        let _lock = self.lock()?;
        let mut job = self.read(id)?;
        if !job.warnings.contains(&warning) {
            job.warnings.push(warning);
            self.save(&job)?;
        }
        Ok(())
    }

    pub(crate) fn record_fresh_session(&self, id: &str, fresh: FreshSession) -> Result<()> {
        let _lock = self.lock()?;
        let mut job = self.read(id)?;
        job.fresh_session = Some(fresh);
        self.save(&job)
    }

    pub(crate) fn previous_task(&self, id: &str, session: &str) -> Result<String> {
        let Some(job) = self.scanned(id) else {
            return Ok("Previous task and reply are unavailable.".into());
        };
        let same_session = job.session.as_deref() == Some(session);
        let reply = if same_session {
            match fs::read_to_string(self.path(id, "md")?) {
                Ok(text) => Some(text),
                Err(error) if error.kind() == io::ErrorKind::NotFound => None,
                Err(error) => return Err(error.into()),
            }
        } else {
            None
        };
        let short = |value: &str| {
            let mut chars = value.chars();
            let mut excerpt: String = chars.by_ref().take(1_500).collect();
            if chars.next().is_some() {
                excerpt.push('…');
            }
            excerpt
        };
        let mut text = format!(
            "Previous task\n{}\n\nPrevious final reply\n{}",
            short(&job.task),
            short(reply.as_deref().unwrap_or("No final reply was recorded."))
        );
        if same_session && let Some(changes) = job.changes {
            text.push_str(&format!("\n\nWorkspace changes\n{}", short(&changes)));
        }
        Ok(text)
    }

    pub fn attempt(&self, id: &str, adapter: &str, config: &Config) -> Result<Option<usize>> {
        self.attempt_with(id, adapter, config, &user_caps())
    }

    pub(super) fn attempt_with(
        &self,
        id: &str,
        adapter: &str,
        config: &Config,
        caps: &BTreeMap<String, usize>,
    ) -> Result<Option<usize>> {
        let lock = self.lock()?;
        let mut job = self.read(id)?;
        ensure!(job.status == Status::Running, "job cancelled");
        let model = config.effective_model(adapter);
        let agent = config.agent(adapter);
        // A fallback that keeps its chair reserves the new agent just like the scheduler does.
        let chairs = (job.agent != agent && caps.contains_key(agent))
            .then(registry::lock_chairs)
            .transpose()?;
        if job.agent != agent {
            let settings = Settings::load(self.0.parent().context("missing room")?)?;
            let mut active = 0;
            let mut waiting = false;
            for mut other in self
                .records()?
                .into_iter()
                .filter(|other| other.agent == agent)
            {
                self.refresh(&mut other)?;
                active += usize::from(other.occupies_chair());
                waiting |= other.status == Status::Queued;
            }
            if waiting
                || !self.agent_available_with(agent, active, job.continues, &settings, caps)?
            {
                job.vacate_chair();
                job.status = Status::Queued;
                job.uncapped = true;
                job.started = Utc::now();
            }
        }
        let account = config.account_name(adapter);
        let config_dir = config.account_dir(adapter);
        if job.agent != agent
            || job.account.as_deref() != Some(account)
            || job.config_dir != config_dir
            || job
                .worker
                .as_ref()
                .and_then(|worker| worker.login.as_deref())
                != config.worker_login()
        {
            job.session = None;
            job.session_at = None;
        }
        job.agent = agent.into();
        job.phase = None;
        job.meeting_guest |= config.meeting_guest;
        job.account = Some(account.to_owned());
        job.config_dir = config_dir;
        job.role = config.role.clone().map(crate::roles::canonical_owned);
        job.model = model;
        if config.role_approved {
            job.role_approval = Some(RoleApproval::of(adapter, config));
        }
        job.effort = config.effort;
        job.worker = used_worker(config);
        job.estimate = config.estimate;
        job.timeout_seconds = Some(config.timeout.as_secs_f64());
        job.hard_timeout_seconds = Some(config.hard_timeout.as_secs_f64());
        self.save(&job)?;
        drop(chairs);
        drop(lock);
        if job.status == Status::Queued {
            self.await_chair(id)?;
            job = self.read(id)?;
        }
        update_cli(|cli| *cli = CliProgress::default());
        Ok(job.chair)
    }

    /// Records why roomia stopped the job at a limit and where its work was saved (C13). The
    /// job's chain and depth go into the work record, with its last progress line.
    pub(crate) fn record_stop(
        &self,
        id: &str,
        stop: Stop,
        mut work: Option<SavedWork>,
    ) -> Result<()> {
        let _lock = self.lock()?;
        let mut job = self.read(id)?;
        if let Some(work) = work.as_mut() {
            work.chain.clone_from(&job.chain);
            work.depth = job.chain.len() + 1;
            if work.last_progress.is_none() {
                work.last_progress = self
                    .path(id, "log")
                    .ok()
                    .and_then(|log| progress_tail(&log, 64 * 1024))
                    .map(|line| events::first_line(&line, 160));
            }
        }
        let at = stop.at;
        job.stop = Some(stop);
        job.work = work;
        job.stages.record_agent_finished(at);
        self.save(&job)
    }

    /// The log file of the job `selector` names, the one the app's "Open log" opens.
    pub fn log_file(&self, selector: &str) -> Result<PathBuf> {
        let id = self.resolve_job_id(selector)?;
        let path = self.path(&id, "log")?;
        ensure!(
            fs::symlink_metadata(&path).is_ok_and(|file| file.is_file()),
            "job {id} has no log"
        );
        Ok(path)
    }

    /// The full job ID for a chair (`3X`), `id ID`, a bare ID or an ID prefix. When nothing
    /// matches, the error is the chair's, which says what to use instead (`use 1F`).
    pub fn resolve_job_id(&self, selector: &str) -> Result<String> {
        self.resolve(selector)
            .or_else(|error| self.resolve_id(selector).map_err(|_| error))
    }

    /// Whether roomia recorded a stop at a limit for the job.
    pub(crate) fn stopped_at_limit(&self, id: &str) -> bool {
        self.read(id).is_ok_and(|job| job.stop.is_some())
    }

    /// Where a `from_saved` call starts: the saved commit of `selector`'s job. Refused, before
    /// any spend, when the job has no saved work or its branch is gone.
    pub fn saved_start(&self, room: &Room, selector: &str) -> Result<SavedStart> {
        let id = self
            .resolve(selector)
            .or_else(|_| self.resolve_id(selector))
            .with_context(|| format!("job {selector} has no saved work"))?;
        let mut job = self.read(&id)?;
        if job.work.as_ref().is_none_or(|work| work.commit.is_none()) && job.send_back_stopped() {
            job = self
                .save_reviewed_work(room, &id)
                .with_context(|| format!("job {id} has no saved work"))?;
        }
        let saved = job.work.as_ref().and_then(|work| {
            let commit = work.commit.clone()?;
            crate::workspace::saved_branch_at(room, &id, &commit).then(|| SavedStart {
                job: id.clone(),
                commit,
                base: work.base.clone(),
                parents: job.parents.clone(),
            })
        });
        saved.with_context(|| format!("job {id} has no saved work"))
    }

    /// Saves the commit the leader reviewed as the work of a job whose send-back timed out,
    /// failed or was cancelled (#379). Done when `from_saved` first asks, so every way a
    /// revision can end is covered.
    fn save_reviewed_work(&self, room: &Room, id: &str) -> Result<Job> {
        let _lock = self.lock()?;
        let mut job = self.read(id)?;
        if job.work.as_ref().is_some_and(|work| work.commit.is_some()) || !job.send_back_stopped() {
            return Ok(job);
        }
        let review = job.reviews.last().context("missing review request")?;
        let saved = crate::workspace::Worktree::load(room, id)?.save_review(
            room,
            &review.base,
            &review.commit,
        )?;
        // A stop at a limit may have recorded work without a commit: keep its other facts.
        let stopped = job.work.take().unwrap_or_default();
        job.work = Some(SavedWork {
            branch: saved.branch,
            commit: saved.commit,
            base: saved.base,
            patch: saved.patch,
            worktree: saved.worktree,
            files: saved.files,
            diff_stat: saved.diff_stat,
            ..stopped
        });
        self.save(&job)?;
        Ok(job)
    }

    /// Records that the job's checkout starts from the saved work of `parent` (`from_saved`):
    /// its chain is the parent's chain plus the parent.
    pub(crate) fn record_from_saved(&self, id: &str, parent: &str) -> Result<SavedWork> {
        let _lock = self.lock()?;
        let parent_job = self.read(parent)?;
        let work = parent_job
            .work
            .clone()
            .with_context(|| format!("job {parent} has no saved work"))?;
        let mut job = self.read(id)?;
        job.from_saved = Some(parent.to_owned());
        // A guest's saved work stays a guest's work (#319).
        job.meeting_guest |= parent_job.meeting_guest;
        job.chain = parent_job.chain.clone();
        job.chain.push(parent.to_owned());
        self.save(&job)?;
        Ok(work)
    }

    /// The commits job `id` starts from besides the room branch: those of the pending jobs that
    /// changed a file it declared it writes, oldest first (#350).
    pub(crate) fn pin_parents(&self, room: &Room, id: &str) -> Result<Vec<Parent>> {
        let new = self.read(id)?;
        let mut pending = self.records_cached()?;
        let now = Utc::now();
        for job in &mut pending {
            project(job, &self.0, now);
        }
        pending.retain(|job| job.id != id && job.seals_pending_work());
        pending.sort_unstable_by(|left, right| {
            (left.stages.called.unwrap_or(left.started), &left.id)
                .cmp(&(right.stages.called.unwrap_or(right.started), &right.id))
        });
        let pending: Vec<String> = pending.into_iter().map(|job| job.id).collect();
        if pending.is_empty() {
            return Ok(Vec::new());
        }
        crate::workspace::pin_parents(room, &pending, &new.paths, new.access.as_ref())
    }

    /// Job `id` writes the room checkout after all, so it keeps the file wait (#350).
    pub(crate) fn record_shared_checkout(&self, id: &str) -> Result<()> {
        let _lock = self.lock()?;
        let mut job = self.read(id)?;
        if job.isolated {
            job.isolated = false;
            self.save(&job)?;
        }
        Ok(())
    }

    /// Records the pending jobs whose commits the checkout of job `id` started from (#350).
    pub(crate) fn record_parents(&self, id: &str, parents: &[Parent]) -> Result<()> {
        let _lock = self.lock()?;
        let mut job = self.read(id)?;
        if job.parents != parents {
            job.parents = parents.to_vec();
            self.save(&job)?;
        }
        Ok(())
    }

    /// Shows why a sealed job waits for one of its parents as its phase, or with `None` that the
    /// wait is over. The job is not in the merge queue meanwhile, so no stage is recorded.
    pub(crate) fn set_parent_wait(&self, id: &str, reason: Option<&str>) -> Result<()> {
        let _lock = self.lock()?;
        let mut job = self.read(id)?;
        if job.status != Status::Merging || job.parent_wait.as_deref() == reason {
            return Ok(());
        }
        job.phase = Some(reason.unwrap_or("queued").into());
        job.parent_wait = reason.map(str::to_owned);
        self.save(&job)
    }

    /// Where a parent whose pinned commit is not on the room branch stands.
    pub(crate) fn parent_state(&self, parent: &Parent) -> ParentState {
        let ended = |why| ParentState::Ended { why, landed: None };
        let Ok(job) = self.projected(&parent.job, Utc::now()) else {
            let gone = self
                .path(&parent.job, "json")
                .is_ok_and(|path| matches!(path.try_exists(), Ok(false)));
            return if gone {
                ended("its record is gone")
            } else {
                ParentState::Open("its record cannot be read")
            };
        };
        if job.review_rejected() && !job.merge_landed() {
            return ended("the leader rejected it");
        }
        if job.merge_landed() {
            return ParentState::Ended {
                why: "it was closed without landing",
                landed: job.landing_commit(),
            };
        }
        match job.status {
            Status::Review => ParentState::Open("it waits for leader review"),
            Status::Merging if job.parent_wait.is_some() => {
                ParentState::Open("it waits for a job it started from")
            }
            Status::Merging => ParentState::Open("it is in the merge queue"),
            Status::Queued | Status::Running | Status::Waiting | Status::Handoff => {
                ParentState::Open("its agent is changing it")
            }
            Status::Blocked if job.dismissed.is_none() => {
                if job
                    .merge
                    .as_ref()
                    .is_some_and(|merge| merge["state"] == "parked")
                {
                    ended(roomia_i18n::t("merge.parent_parked", "it was parked"))
                } else {
                    ParentState::Open("it is blocked")
                }
            }
            _ if job.error.as_deref() == Some(CANCELLED_ERROR) => ended("it was cancelled"),
            _ if job.dismissed.is_some() => ended("the leader dismissed it"),
            _ => ended("it ended without landing"),
        }
    }

    /// A continued job (`continue: ID`) whose earlier job has saved work it does not start
    /// from: the fact line that says so, so the clean checkout is never silent.
    pub(crate) fn unused_saved_work(&self, parent: &str) -> Option<String> {
        let job = self.read(parent).ok()?;
        let branch = job.work.as_ref()?.branch.clone()?;
        Some(format!(
            "Your checkout starts from a clean checkout; job {parent} has saved work on {branch}."
        ))
    }

    /// Notes that the adapter saw the turn's shell commands, and keeps the ones outside the
    /// job's `expected_shell` (#247). Only a job with a list is compared; record only, never a
    /// refusal.
    pub(crate) fn record_shell_commands(&self, id: &str, ran: &[String]) -> Result<()> {
        let _lock = self.lock()?;
        let mut job = self.read(id)?;
        job.shell_seen = true;
        if let Some(found) = crate::expected_shell::deviations(&job.expected_shell, ran)
            .filter(|_| !job.expected_shell.is_empty())
        {
            match &mut job.shell_deviations {
                Some(existing) => existing.merge(found),
                None => job.shell_deviations = Some(found),
            }
        }
        self.save(&job)
    }

    pub(crate) fn record_limit_hit(&self, id: &str) -> Result<()> {
        let _lock = self.lock()?;
        let mut job = self.read(id)?;
        job.limit_hit = true;
        self.save(&job)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::thread::{Author, DeliveryState, NewTurn, OperationId};

    #[test]
    fn only_parked_merges_end_an_undismissed_blocked_parent_wait() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        blocked(&jobs, "h0001", 1)?;
        let parent = Parent {
            job: "h0001".into(),
            base: "base".into(),
            commit: "head".into(),
        };
        assert!(matches!(jobs.parent_state(&parent), ParentState::Open(_)));
        let mut job = jobs.read(&parent.job)?;
        job.merge = Some(json!({"state":"parked"}));
        jobs.save(&job)?;
        assert!(matches!(
            jobs.parent_state(&parent),
            ParentState::Ended { landed: None, .. }
        ));
        Ok(())
    }

    #[test]
    fn session_thread_includes_later_jobs_and_only_their_threads() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        history_job(&jobs, "h0001", Some("work"), Some("s1"), 1)?;
        history_job(&jobs, "h0002", Some("other"), Some("s1"), 2)?;
        history_job(&jobs, "h0003", Some("work"), Some("s1"), 3)?;
        history_job(&jobs, "h0004", Some("work"), None, 4)?;
        for id in ["h0001", "h0002", "h0004"] {
            Thread::append(
                room.path(),
                &ThreadId::new(id)?,
                NewTurn {
                    operation: OperationId::new("first")?,
                    author: Author::Person,
                    text: id.into(),
                    state: DeliveryState::Queued,
                    strict: false,
                    job: None,
                },
                Utc::now(),
            )?;
        }
        let resolve = |selector: &str| -> Result<(Vec<String>, Vec<String>)> {
            let found = crate::view::session_thread(&room, selector)?;
            Ok((
                found.jobs.into_iter().map(|job| job.job_id).collect(),
                found
                    .threads
                    .into_iter()
                    .map(|thread| thread.id.to_string())
                    .collect(),
            ))
        };
        let owned = |ids: &[&str]| ids.iter().map(|id| id.to_string()).collect::<Vec<_>>();
        for selector in ["h0001", "h0003"] {
            assert_eq!(
                resolve(selector)?,
                (owned(&["h0001", "h0003"]), owned(&["h0001"]))
            );
        }
        assert_eq!(resolve("h0004")?, (owned(&["h0004"]), owned(&["h0004"])));
        Ok(())
    }

    #[test]
    fn session_history_groups_only_the_exact_session() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        history_job(&jobs, "h0001", Some("work"), Some("s1"), 1)?;
        history_job(&jobs, "h0002", Some("work"), Some("s1"), 2)?;
        history_job(&jobs, "h0003", Some("other"), Some("s1"), 3)?;
        history_job(&jobs, "h0004", Some("work"), Some("s2"), 4)?;
        history_job(&jobs, "h0005", Some("work"), Some("s1"), 5)?;
        history_job(&jobs, "h0006", Some("work"), Some(""), 6)?;
        history_job(&jobs, "h0007", Some("work"), Some(""), 7)?;
        history_job(&jobs, "h0008", Some("work"), None, 8)?;
        let ids = |id: &str| -> Result<Vec<String>> {
            Ok(jobs
                .session_history(&room, id)?
                .into_iter()
                .map(|entry| entry.job_id)
                .collect())
        };
        assert_eq!(ids("h0005")?, ["h0001", "h0002", "h0005"]);
        assert_eq!(ids("h0002")?, ["h0001", "h0002"]);
        assert_eq!(ids("h0003")?, ["h0003"]);
        assert_eq!(ids("h0006")?, ["h0006"]);
        assert_eq!(ids("h0007")?, ["h0007"]);
        assert_eq!(ids("h0008")?, ["h0008"]);
        let entry = jobs.session_history(&room, "h0004")?.remove(0);
        assert_eq!(entry.task, "h0004");
        assert_eq!(entry.log_path, jobs.path("h0004", "log")?);
        Ok(())
    }

    #[test]
    fn session_history_sums_costs_and_attaches_revisions() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        history_job(&jobs, "h0001", Some("work"), Some("s1"), 1)?;
        let mut job = jobs.read("h0001")?;
        let mut verdict = review_verdict(ReviewAction::SentBack, "tighten it")?;
        verdict.log_offset = Some(42);
        job.reviews.push(ReviewRequest {
            base: "base".into(),
            commit: "commit".into(),
            requested: Utc::now(),
            receipt: None,
            verdict: Some(verdict),
            dropped: None,
            followup: Default::default(),
        });
        jobs.save(&job)?;
        for tokens in [10, 5] {
            room.log_cost(serde_json::from_value(json!({
                "time": Utc::now(), "agent": "claude", "account": "work", "model": null,
                "effort": null, "input_tokens": tokens, "cached_tokens": 1,
                "output_tokens": 2, "seconds": 1.0, "session": "s1", "job": "h0001",
            }))?)?;
        }
        let entry = jobs.session_history(&room, "h0001")?.remove(0);
        assert_eq!(
            entry.usage,
            Usage {
                input_tokens: 15,
                cached_tokens: 2,
                output_tokens: 4
            }
        );
        assert_eq!(entry.revisions.len(), 1);
        assert_eq!(entry.revisions[0].reason, "tighten it");
        assert_eq!(entry.revisions[0].at_offset, Some(42));
        Ok(())
    }

    #[test]
    fn a_command_outside_expected_shell_is_recorded_and_one_inside_is_not() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let jobs = Jobs::at(temp.path().join("jobs"));
        fs::create_dir_all(temp.path().join("jobs"))?;
        let config = Config::default();
        let mut job = Job::running("listed".into(), "claude", &config, "task", u32::MAX);
        job.expected_shell = vec!["cargo fmt*".into(), "git log*".into()];
        jobs.save(&job)?;
        jobs.record_shell_commands("listed", &["cargo fmt --all".into(), "git log -1".into()])?;
        let clean = jobs.read("listed")?;
        assert_eq!(clean.shell_deviations, None);
        assert!(
            serde_json::to_value(&clean)?
                .get("shell_deviations")
                .is_none()
        );
        assert!(jobs.view(&clean, 0)?.get("shell_deviations").is_none());

        jobs.record_shell_commands("listed", &["cargo fmt".into(), "rm -rf target".into()])?;
        jobs.record_shell_commands("listed", &["curl example.com".into()])?;
        let job = jobs.read("listed")?;
        let expected = json!({"count": 2, "commands": ["rm -rf target", "curl example.com"]});
        assert_eq!(
            serde_json::to_value(&job)?["expected_shell"][0],
            "cargo fmt*"
        );
        assert_eq!(jobs.view(&job, 0)?["shell_deviations"], expected);

        // shell_free has no list: nothing is compared or recorded.
        let mut free = Job::running("free".into(), "claude", &config, "task", u32::MAX);
        free.shell_free = Some("open investigation".into());
        jobs.save(&free)?;
        jobs.record_shell_commands("free", &["rm -rf target".into()])?;
        let free = jobs.read("free")?;
        assert_eq!(free.shell_deviations, None);
        assert_eq!(
            serde_json::to_value(&free)?["shell_free"],
            "open investigation"
        );
        Ok(())
    }

    #[test]
    fn an_adapter_that_cannot_see_commands_records_nothing() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let jobs = Jobs::at(temp.path().join("jobs"));
        fs::create_dir_all(temp.path().join("jobs"))?;
        let mut job = Job::running("agy".into(), "agy", &Config::default(), "task", u32::MAX);
        job.expected_shell = vec!["cargo fmt*".into()];
        jobs.save(&job)?;
        // agy's reply shows no commands: the turn carries none, as if observed and clean.
        let turn = crate::adapter::turn(Some("s"), Some("done"), Default::default())?;
        assert!(turn.shell_commands.is_none());
        crate::adapter::record_shell(&jobs, "agy", &turn);
        let job = jobs.read("agy")?;
        let record = serde_json::to_value(&job)?;
        assert!(record.get("shell_deviations").is_none(), "{record}");
        assert!(jobs.view(&job, 0)?.get("shell_deviations").is_none());
        assert!(job.warnings.is_empty());
        Ok(())
    }

    #[test]
    fn a_continued_guest_session_keeps_the_new_job_in_guest_review() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let jobs = Jobs::at(temp.path().join("jobs"));
        fs::create_dir_all(&jobs.0)?;
        let guest = Config {
            meeting_guest: true,
            ..Config::default()
        };
        jobs.save(&Job::running("guest".into(), "codex", &guest, "edit", 1))?;
        seated(&jobs, "next", 1)?;
        let mut config = Config::default();
        config.sessions.continuation = Continue::Job("gue".into());
        jobs.inherit_guest_restrictions(&mut config)?;
        assert_eq!(config.sessions.continuation, Continue::Job("guest".into()));
        assert!(config.meeting_guest);
        jobs.attempt_with("next", "codex", &config, &BTreeMap::new())?;
        assert!(jobs.read("next")?.meeting_guest);
        fs::write(jobs.path("guest", "json")?, "{")?;
        assert!(jobs.inherit_guest_restrictions(&mut config).is_err());
        Ok(())
    }

    #[test]
    fn chain_depth_recorded() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let project = roomia_platform::fs::canonicalize(temp.path())?;
        let room = Room::init(&project)?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        let at = Utc::now();
        for id in ["a1", "b2", "c3"] {
            let job = Job::running(id.into(), "codex", &Config::default(), "task", 1);
            jobs.save(&job)?;
        }
        jobs.record_stop("a1", sample_stop(at), Some(sample_work(&project, "a1", 2)))?;
        assert!(jobs.stopped_at_limit("a1"));
        assert!(!jobs.stopped_at_limit("b2"));
        assert_eq!(jobs.read("a1")?.work.unwrap().depth, 1);
        // `continue` alone: the clean checkout is said out loud.
        assert_eq!(
            jobs.unused_saved_work("a1").as_deref(),
            Some(
                "Your checkout starts from a clean checkout; job a1 has saved work on \
                 roomia/job/a1."
            )
        );
        assert_eq!(jobs.unused_saved_work("b2"), None);

        let work = jobs.record_from_saved("b2", "a1")?;
        assert_eq!(work.files, ["src/f1.rs", "src/f2.rs"]);
        jobs.record_stop("b2", sample_stop(at), Some(sample_work(&project, "b2", 1)))?;
        jobs.record_from_saved("c3", "b2")?;
        jobs.record_stop("c3", sample_stop(at), Some(sample_work(&project, "c3", 1)))?;

        let c3 = jobs.read("c3")?;
        assert_eq!(c3.from_saved.as_deref(), Some("b2"));
        assert_eq!(c3.chain, ["a1", "b2"]);
        let work = c3.work.as_ref().unwrap();
        assert_eq!(
            (work.chain.as_slice(), work.depth),
            (&["a1".to_owned(), "b2".to_owned()][..], 3)
        );
        let message = stopped_message(&c3).unwrap();
        assert!(
            message.contains("in 15 min.\nThis is step 3 of chain a1 > b2 > c3.\nWhat should"),
            "{message}"
        );
        let mut view = json!({});
        add_stop_facts(&mut view, &c3);
        assert_eq!(view["depth"], 3);
        assert_eq!(view["chain"], json!(["a1", "b2"]));
        assert_eq!(view["message"], message.as_str());
        Ok(())
    }

    #[test]
    fn from_saved_without_work_refuses() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let project = roomia_platform::fs::canonicalize(temp.path())?;
        let room = Room::init(&project)?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        let refused = |selector: &str| {
            jobs.saved_start(&room, selector)
                .err()
                .map(|error| format!("{error:#}"))
                .unwrap_or_default()
        };
        assert!(refused("nosuch").contains("job nosuch has no saved work"));
        let job = Job::running("plain".into(), "codex", &Config::default(), "task", 1);
        jobs.save(&job)?;
        assert!(refused("plain").contains("job plain has no saved work"));
        assert!(jobs.record_from_saved("plain", "plain").is_err());
        // A record that names a branch Git does not have is refused too.
        jobs.record_stop(
            "plain",
            sample_stop(Utc::now()),
            Some(sample_work(&project, "plain", 1)),
        )?;
        assert!(refused("plain").contains("job plain has no saved work"));
        Ok(())
    }

    /// The leader's own account hit the cap: the stop is still saved and recorded, and the ask
    /// waits unread in the event log for the next leader session; nothing marks it seen.
    #[test]
    fn leader_account_stop_still_saved() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let project = roomia_platform::fs::canonicalize(temp.path())?;
        let room = Room::init(&project)?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        let mut job = Job::running("lead1".into(), "claude", &Config::default(), "task", 1);
        job.background = Some(true);
        jobs.save(&job)?;
        jobs.record_workspace_warning("lead1", Some("Job worktree retained at /x\nsteps".into()))?;
        jobs.record_stop(
            "lead1",
            sample_stop(Utc::now()),
            Some(sample_work(&project, "lead1", 2)),
        )?;
        let cap = crate::share_watch::ShareReached(
            "claude crossed its cap during the job: 5h".into(),
            false,
        )
        .into();
        jobs.finish("lead1", Err(&cap))?;

        let job = jobs.read("lead1")?;
        assert_eq!(job.status, Status::StoppedAtLimit);
        assert!(!job.limit_hit && job.partial_work);
        assert_eq!(job.workspace_warning, None);
        assert!(job.unread_at(Utc::now()));
        let inbox = jobs.inbox(true)?;
        let text = serde_json::to_string(&inbox.unread)?;
        assert!(text.contains("\"kind\":\"stopped_at_limit\""), "{text}");
        assert!(
            text.contains("lead1: stopped at limit (saved: roomia/job/lead1)"),
            "{text}"
        );
        assert!(
            text.contains("What should happen to the rest of this task?"),
            "{text}"
        );
        // Reading the inbox does not deliver it; only a written reply moves the cursor.
        assert_eq!(events::cursor(room.path()), 0);
        assert!(jobs.read("lead1")?.seen_at.is_none());
        // The result the leader reads is the ask.
        let error = jobs.result("lead1").unwrap_err().to_string();
        assert!(
            error.starts_with("Job lead1 (claude, task) was stopped at a limit."),
            "{error}"
        );
        Ok(())
    }

    #[test]
    fn copilot_exhaustion_preserves_work_but_a_room_cap_is_not_a_provider_stop() {
        let error = anyhow::Error::new(crate::adapters::copilot::QuotaRefused("credits".into()))
            .context("checkout");
        assert!(Stop::from_error(&error, "copilot", false).is_none());
        let stop = Stop::from_error(&error, "copilot", true).unwrap();
        assert_eq!(stop.kind, StopKind::ProviderWindow);
        assert!(stop.reading.contains("credits"));
        let room = anyhow::Error::new(crate::quota::LimitReached("room cap".into()));
        assert!(Stop::from_error(&room, "copilot", true).is_none());
    }

    #[test]
    fn share_reached_without_a_stop_record_stays_limit_hit() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        seated(&jobs, "early", 1)?;
        let cap = crate::share_watch::ShareReached("cap".into(), true).into();
        jobs.finish("early", Err(&cap))?;
        let job = jobs.read("early")?;
        assert_eq!(job.status, Status::LimitHit);
        assert!(job.stop.is_none() && job.limit_hit);
        Ok(())
    }

    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    #[test]
    fn chair_and_cost_totals_are_the_same_before_and_after_a_move() -> Result<()> {
        type Totals = (Vec<(String, Option<usize>, Status)>, usize, u64, u64, u64);
        fn totals(room: &Room) -> Result<Totals> {
            let mut chairs: Vec<_> = Jobs::new(room)
                .records()?
                .into_iter()
                .map(|job| (job.id, job.chair, job.status))
                .collect();
            chairs.sort_by(|a, b| a.0.cmp(&b.0));
            let costs = room.cost_history()?;
            Ok((
                chairs,
                costs.len(),
                costs.iter().map(|entry| entry.input_tokens).sum(),
                costs.iter().map(|entry| entry.cached_tokens).sum(),
                costs.iter().map(|entry| entry.output_tokens).sum(),
            ))
        }

        let temp = tempfile::tempdir()?;
        let _state = crate::state::test_state::StateHome::set(temp.path().join("state"));
        let old = temp.path().join("old");
        let moved = temp.path().join("moved");
        let (room, _) = enrolled_room(&old)?;
        let jobs = Jobs::new(&room);
        for (index, id) in ["tot1a", "tot2b", "tot3c"].into_iter().enumerate() {
            let mut job = Job::running(id.into(), "codex", &Config::default(), "t", u32::MAX);
            job.status = Status::Done;
            job.chair = Some(index + 1);
            job.finished = Some(Utc::now());
            jobs.save(&job)?;
            room.log_cost(fence_cost(id, 1_000 * (index as u64 + 1)))?;
        }
        let before = totals(&room)?;
        assert_eq!(before.1, 3);

        fs::rename(&old, &moved)?;
        let after_room = Room::open(&moved)?;
        assert_eq!(totals(&after_room)?, before);
        // A late cost from the handle opened before the move is refused, not split off.
        assert!(room.log_cost(fence_cost("tot3c", 5)).is_err());
        assert_eq!(totals(&after_room)?, before);
        Ok(())
    }
}
