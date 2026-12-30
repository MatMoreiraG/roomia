use super::*;

impl Jobs {
    /// Reads job records without taking the jobs lock, since a vault save may already hold it.
    pub(crate) fn vault_running(room: &Path, excluding: Option<&str>) -> Result<Vec<String>> {
        let jobs = Self::at(room.join("jobs"));
        let mut running: Vec<_> = jobs
            .records()?
            .into_iter()
            .filter(|job| {
                Some(job.id.as_str()) != excluding
                    && (job.status == Status::Running || job.stopping)
                    && runner_alive(&jobs.0, &job.id, job.pid, job.birth_here())
            })
            .map(|job| job.id)
            .collect();
        running.sort();
        Ok(running)
    }

    /// Every job of the room at `room`, as a leader session note lists them (no jobs lock: the
    /// vault lock may be held).
    pub(crate) fn leader_jobs(room: &Path) -> Result<Vec<crate::vault::LeaderJob>> {
        Ok(Self::at(room.join("jobs"))
            .records()?
            .into_iter()
            .map(|job| crate::vault::LeaderJob {
                status: serde_json::to_value(job.status)
                    .ok()
                    .and_then(|value| value.as_str().map(str::to_owned))
                    .unwrap_or_default(),
                account: job.account.unwrap_or_else(|| job.agent.clone()),
                id: job.id,
                started: job.started,
                parent_session: job.parent_session,
            })
            .collect())
    }

    /// The account authorized to write this running job's vault draft.
    pub fn vault_draft_writer(&self, id: &str) -> Result<String> {
        let job = self.read(id)?;
        ensure!(
            job.status == Status::Running
                && job.vault.as_ref().is_some_and(|run| run.had_draft)
                && runner_alive(&self.0, &job.id, job.pid, job.birth_here()),
            "this call has no writable draft"
        );
        Ok(job.account.unwrap_or(job.agent))
    }

    pub fn lesson_job(&self, agent: &str, id: Option<&str>) -> Result<Option<JobContext>> {
        let job = if let Some(id) = id {
            let job = self.read(&self.resolve_id(id)?)?;
            ensure!(
                job.agent == agent,
                "job {} belongs to {}, expected {agent}",
                job.id,
                job.agent
            );
            Some(job)
        } else {
            self.records()?
                .into_iter()
                .filter(|job| job.agent == agent && !job.status.pending() && job.finished.is_some())
                .max_by(|a, b| (a.finished, &a.id).cmp(&(b.finished, &b.id)))
        };
        Ok(job.map(|job| self.lesson_context(&job, job.finished)))
    }

    pub(super) fn comparison(
        &self,
        job: &Job,
        include: impl Fn(&str) -> bool,
    ) -> Option<Comparison> {
        let room = Room::open(self.0.parent()?).ok()?;
        cost_summary::compare_with_history(&room.cost_history().ok()?, &job.id, include)
            .filter(|comparison| comparison.agent == job.agent)
    }

    fn lesson_context(&self, job: &Job, finished: Option<DateTime<Utc>>) -> JobContext {
        let garden = job.is_garden_job();
        let comparison = self.comparison(job, |id| {
            !garden && !self.read(id).is_ok_and(|job| job.is_garden_job())
        });
        let usage = comparison
            .as_ref()
            .map(Comparison::usage)
            .or_else(|| serde_json::from_value::<Usage>(job.result.as_ref()?.clone()).ok());
        JobContext {
            job: job.id.clone(),
            model: job.model.clone(),
            effort: job.effort,
            role: job.role.clone(),
            seconds: finished
                .map(|time| (time - job.started).num_milliseconds().max(0) as f64 / 1000.0),
            usage,
            median: comparison.as_ref().and_then(Comparison::median_ratios),
        }
    }

    /// Record stops on attempts that will be replaced by a fallback in the same job.
    pub fn note_attempt_stop(&self, id: &str, error: &anyhow::Error) {
        if let Some(stop) = stop_lesson(error)
            && let Ok(job) = self.read(id)
            && !job.is_garden_job()
        {
            let now = Utc::now();
            let context = self.lesson_context(&job, Some(now));
            self.append_facts(&job, now, context, vec![stop]);
        }
    }

    pub(super) fn note_completion_facts(&self, job: &Job, stop: Option<&'static str>) {
        if job.is_garden_job() {
            return;
        }
        let Some(finished) = job.finished else { return };
        let context = self.lesson_context(job, Some(finished));
        let mut facts: Vec<_> = stop.into_iter().collect();
        if let Some(median) = &context.median {
            facts.extend(median.outliers());
        }
        if let Some(merge) = &job.merge
            && let Ok(outcome) = serde_json::from_value::<MergeOutcome>(merge.clone())
        {
            let passed = !outcome.tests.is_empty()
                && outcome
                    .tests
                    .iter()
                    .all(|test| matches!(test.state.as_str(), "passed" | "passed_on_retry"));
            if passed && (outcome.passed_on_retry || job.merge_retried) {
                facts.push("Merge queue tests passed on retry.");
            }
            if outcome.state == MergeState::Conflict || !outcome.conflicts.is_empty() {
                facts.push("Merge queue found a conflict.");
            }
            if outcome.tests.iter().any(|test| test.state == "timed_out") {
                facts.push("Merge queue test stopped at the timeout.");
            }
            if passed
                && let Ok(path) = self.path(&job.id, "md")
                && let Ok(reply) = fs::read_to_string(path)
                && cargo_test_counts(&reply).failed > 0
            {
                facts.push("Agent reported failing tests, but the merge queue tests passed.");
            }
        }
        self.append_facts(job, finished, context, facts);
    }

    pub(crate) fn prepare_vault(
        &self,
        id: &str,
        vault: &Vault,
        task: &str,
        checkout_base: Option<&str>,
        draft: bool,
        report: bool,
    ) -> Result<Option<PreparedVault>> {
        if !vault.exists() {
            return Ok(None);
        }
        let base = checkout_base
            .map(str::to_owned)
            .or_else(|| vault.project_head());
        let (candidates, pointers) = {
            let _lock = self.lock()?;
            vault.audit_before_job(id)?;
            let job = self.read(id)?;
            let mut candidates = job.paths.clone();
            if let Some(plan_id) = job.plan_id.as_deref() {
                if candidates.is_empty()
                    && let Some(room) = self.0.parent()
                    && let Ok(plan) = crate::plan::Plan::load(room, plan_id)
                    && let Some(found) = plan
                        .tasks
                        .iter()
                        .find(|t| t.job.as_deref() == Some(id) || t.prompt == task)
                {
                    candidates.extend(found.paths.iter().cloned());
                }
                if let Some(prev) = self.previous_plan_job(plan_id, id)
                    && let Some(prev_vault) = &prev.vault
                {
                    for change in &prev_vault.changes {
                        candidates.push(change.path().to_owned());
                    }
                }
            }
            candidates.extend(crate::vault::retrieve::extract_paths(
                task,
                vault.workspace(),
            ));
            let pointers = vault.pointers(task, &candidates)?;
            (candidates, pointers)
        };
        let _ = candidates;
        let _lock = self.lock()?;
        let mut job = self.read(id)?;
        job.vault = Some(JobVault {
            base,
            checkout: checkout_base.is_some(),
            changes: Vec::new(),
            checked: None,
            logged_at: None,
            shown: pointers.shown.clone(),
            pointer_lines: pointers.lines,
            pointer_tokens: pointers.tokens,
            pointer_stale: pointers.stale,
            had_draft: draft,
            report_off: !report,
            metrics_logged: false,
            retries: 0,
            facts: Vec::new(),
            landed: false,
        });
        self.save(&job)?;
        let draft = draft.then(|| vault.prepare_draft(id)).transpose()?;
        Ok(Some(PreparedVault { pointers, draft }))
    }

    fn previous_plan_job(&self, plan_id: &str, current_id: &str) -> Option<Job> {
        let entries = fs::read_dir(&self.0).ok()?;
        let mut best: Option<Job> = None;
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(OsStr::to_str) != Some("json") {
                continue;
            }
            let Ok(bytes) = fs::read(&path) else {
                continue;
            };
            let Ok(job) = serde_json::from_slice::<Job>(&bytes) else {
                continue;
            };
            if job.plan_id.as_deref() == Some(plan_id)
                && job.id != current_id
                && job.finished.is_some()
                && best
                    .as_ref()
                    .is_none_or(|prev| job.finished > prev.finished)
            {
                best = Some(job);
            }
        }
        best
    }

    pub(crate) fn keep_job_facts(&self, id: &str, reply: &str, head: Option<&str>) -> Result<()> {
        let (facts, warnings) = crate::vault::explain_reply::job_facts(reply, head);
        if facts.is_empty() && warnings.is_empty() {
            return Ok(());
        }
        let _lock = self.lock()?;
        let mut job = self.read(id)?;
        if let Some(run) = &mut job.vault {
            run.facts = facts;
            job.warnings.extend(warnings);
            self.save(&job)?;
        }
        Ok(())
    }

    pub(crate) fn record_vault_changes(
        &self,
        id: &str,
        vault: &Vault,
        workspace: &Path,
        report: &crate::workspace::Report,
    ) -> Result<()> {
        if !vault.exists() {
            return Ok(());
        }
        let _lock = self.lock()?;
        let mut job = self.read(id)?;
        if let Some(run) = &mut job.vault {
            let mut paths = report.blame.clone().unwrap_or_default();
            paths.extend(report.commit_blame.iter().cloned());
            run.changes = changed_paths(workspace, run.base.as_deref(), None, &paths);
            run.checked = (!run.checkout).then(|| vault.project_head()).flatten();
            self.save(&job)?;
        }
        Ok(())
    }

    pub(super) fn note_vault_completion(&self, job: &mut Job) {
        if let Err(error) = self.record_vault_completion(job) {
            eprintln!(
                "Warning: could not update the vault for job {}: {error:#}",
                job.id
            );
        }
    }

    fn record_vault_completion(&self, job: &mut Job) -> Result<()> {
        let (Some(run), Some(finished)) = (&mut job.vault, job.finished) else {
            return Ok(());
        };
        let room = Room::open(self.0.parent().context("missing room")?)?;
        let workspace = room.workspace();
        let vault = Vault::at(room.path(), &workspace).fenced(self.1.clone());
        if !vault.exists() {
            return Ok(());
        }
        let first_record = run.logged_at.is_none();
        if first_record {
            vault.audit_after_job(&job.id)?;
        }
        let at = *run
            .logged_at
            .get_or_insert_with(|| finished.with_timezone(&Local).fixed_offset());
        if first_record {
            self.save(job)?;
        }
        // Same rule as everywhere else: `MergeState::landed`, not a list of state names.
        let landed = if job.merge_landed() {
            job.merge.as_ref()
        } else {
            None
        };
        let merge_commit = landed.and_then(|merge| merge["to"].as_str());
        // A checkout job that ended without landing keeps its filled draft, filed marked
        // `not-landed`. A blocked merge still waits for a retry or a dismissal; a landed one
        // files as usual.
        let not_landed = job.vault.as_ref().is_some_and(|run| run.checkout)
            && landed.is_none()
            && !job.status.pending()
            && (job.dismissed.is_some() || job.status != Status::Blocked || job.review_rejected());
        let changes = landed
            .and_then(|merge| {
                if merge["batch"].is_null() {
                    return Some((merge["from"].as_str()?, merge["to"].as_str()?));
                }
                // One commit landed several jobs (#350): only its own commits say what this one
                // changed.
                Some((merge["source"]["base"].as_str()?, merge["head"].as_str()?))
            })
            .filter(|(base, end)| base != end)
            .map(|(base, end)| {
                changed_paths(&workspace, Some(base), Some(end), &Default::default())
            })
            .filter(|paths| !paths.is_empty());
        if let Some(changes) = &changes
            && let Some(run_mut) = job.vault.as_mut()
        {
            run_mut.changes.clone_from(changes);
            self.save(job)?;
        }
        let run = job.vault.as_ref().context("missing vault record")?;
        let checked = if run.checkout {
            merge_commit.or(run.base.as_deref())
        } else {
            run.checked.as_deref().or(run.base.as_deref())
        };
        let reply = fs::read_to_string(self.path(&job.id, "md")?).unwrap_or_default();
        let status = serde_json::to_value(job.status)?;
        let active_changes = changes.as_deref().unwrap_or(&run.changes);
        let log_metrics = job.status != Status::Merging && !run.metrics_logged;
        let draft_filled = if log_metrics && run.had_draft {
            vault.draft_is_filled(&job.id).ok().flatten()
        } else {
            None
        };
        let misses = if log_metrics {
            let changed_list: Vec<String> =
                active_changes.iter().map(|c| c.path().to_owned()).collect();
            vault
                .misses(&changed_list, &run.shown, &job.id)
                .unwrap_or(0)
        } else {
            0
        };
        let merge = job.merge.as_ref().and_then(|merge| {
            let state = merge["state"].as_str()?;
            Some(match merge["reason"].as_str() {
                Some(reason) => format!("{state}: {reason}"),
                None => state.to_owned(),
            })
        });
        let tokens = room.costs().ok().and_then(|costs| {
            let mine: Vec<_> = costs
                .iter()
                .filter(|entry| entry.job.as_deref() == Some(job.id.as_str()))
                .collect();
            (!mine.is_empty()).then(|| {
                mine.iter().fold((0, 0), |(input, output), entry| {
                    (input + entry.input_tokens, output + entry.output_tokens)
                })
            })
        });
        let local = |time: DateTime<Utc>| time.with_timezone(&Local).fixed_offset();
        let filed = vault.record_job_filed(&JobNote {
            id: &job.id,
            agent: &job.agent,
            account: job.account.as_deref().unwrap_or(&job.agent),
            model: job.model.as_deref(),
            effort: job.effort.map(Effort::name),
            role: job.role.as_deref(),
            status: if landed.is_some() {
                "merged"
            } else {
                status.as_str().unwrap_or_default()
            },
            seconds: (finished - job.started).num_seconds().max(0),
            plan: job.plan_id.as_deref(),
            merge_commit,
            at,
            reply: &reply,
            changes: active_changes,
            checked,
            ingest: !run.checkout || landed.is_some() || job.dismissed.is_some() || not_landed,
            task: &job.task,
            error: job.error.as_deref(),
            violation: job.violation.as_deref(),
            workspace_warning: job.workspace_warning.as_deref(),
            merge: merge.as_deref(),
            chair: job.chair.or_else(|| {
                job.vacated_chairs
                    .iter()
                    .max_by_key(|(_, left)| **left)
                    .map(|(chair, _)| *chair)
            }),
            parent_session: job.parent_session.as_deref(),
            plan_task: job.plan_task,
            tokens,
            attempt: run.retries + 1,
            started: local(job.started),
            finished: local(finished),
            report: !run.report_off,
            not_landed,
            conversation: job.conversation_end.as_deref(),
        })?;
        if not_landed && let Some(note) = filed {
            let warning = format!("Vault: the draft was filed as not landed: {note}");
            if !job.warnings.contains(&warning) {
                job.warnings.push(warning);
                self.save(job)?;
            }
        }
        // Notes a checkout job left in its outbox are filed once its work has landed.
        if run.checkout && landed.is_some() {
            match vault.ingest_outbox(&job.id, job.account.as_deref().unwrap_or(&job.agent)) {
                Ok(Some(done)) => {
                    for warning in &done.warnings {
                        eprintln!("Warning: vault outbox of job {}: {warning}", job.id);
                    }
                }
                Ok(None) => {}
                Err(error) => eprintln!(
                    "Warning: could not file the outbox of job {}: {error:#}",
                    job.id
                ),
            }
        }
        if log_metrics {
            let lines = run.pointer_lines;
            let stale = run.pointer_stale;
            let stale_share = if lines == 0 {
                0.0
            } else {
                stale as f64 / lines as f64
            };
            let metric = crate::vault::metrics::JobMetric {
                job: job.id.clone(),
                at,
                lines,
                tokens: run.pointer_tokens,
                stale,
                stale_share,
                shown: run.shown.clone(),
                misses,
                draft_filled,
                struggle: Self::job_struggled(job, finished),
            };
            crate::vault::metrics::append_metric(room.path(), &metric)?;
            if let Some(run_mut) = job.vault.as_mut() {
                run_mut.metrics_logged = true;
                self.save(job)?;
            }
        }
        // A checkout job lands when its merge does; a job working in the workspace itself has
        // landed once it stopped.
        let run = job.vault.as_ref().context("missing vault record")?;
        let lands = landed.is_some() || (!run.checkout && !job.status.pending());
        if lands && !run.landed {
            let paths: Vec<String> = run
                .changes
                .iter()
                .map(|change| change.path().to_owned())
                .collect();
            if landed.is_some() || job.status == Status::Done {
                for fact in &run.facts {
                    let actor = crate::vault::NoteActor::Agent {
                        writer: &job.agent,
                        job: &job.id,
                    };
                    let result = if paths.contains(&fact.file) {
                        vault.file_job_fact(actor, fact)
                    } else {
                        Err(anyhow::anyhow!("file not tracked among this job's changes"))
                    };
                    if let Err(reason) = result {
                        job.warnings
                            .push(format!("Job fact {} refused: {reason}", fact.number));
                    }
                }
            }
            if !paths.is_empty() {
                match vault.after_landing(&Landing {
                    job: &job.id,
                    paths: &paths,
                    at,
                }) {
                    Ok(done) => {
                        for warning in &done.warnings {
                            eprintln!("Warning: vault after job {}: {warning}", job.id);
                        }
                        if !done.stale_claims.is_empty() {
                            eprintln!(
                                "Note: after job {}, claims that need a look: {}; see \
                                 `roomia vault claim check`.",
                                job.id,
                                done.stale_claims.join(", ")
                            );
                        }
                        if done.commands_stale {
                            eprintln!(
                                "Note: job {} changed the CLI commands or MCP tools; run \
                                 `roomia vault inventory` to refresh their notes.",
                                job.id
                            );
                        }
                    }
                    Err(error) => eprintln!(
                        "Warning: could not refresh the vault after job {}: {error:#}",
                        job.id
                    ),
                }
                // The landing queued vault work; the auto garden picks its own batches (issue
                // 184). Nothing is spawned while gardening is off.
                if vault.garden_daily_tokens() > 0 {
                    kick_auto_garden(room.path());
                }
                // A job declared read-only landed nothing of its own. The wiki writers are
                // such jobs: edits made while one ran must not start the next refresh.
                let read_only = job.access.as_ref().is_some_and(|access| {
                    access.edit.is_empty() && access.moved.is_empty() && access.shared.is_empty()
                });
                if landed.is_some() || !read_only {
                    match vault.queue_wiki_auto(&paths) {
                        Ok(queued) if !queued.is_empty() => kick_auto_wiki(room.path()),
                        Ok(_) => {}
                        Err(error) => eprintln!(
                            "Warning: could not queue the wiki refresh after job {}: {error:#}",
                            job.id
                        ),
                    }
                }
            }
            if let Some(run_mut) = job.vault.as_mut() {
                run_mut.landed = true;
                self.save(job)?;
            }
        }
        Ok(())
    }

    fn job_struggled(job: &Job, finished: DateTime<Utc>) -> bool {
        if job.merge_retried {
            return true;
        }
        if let Some(merge) = &job.merge
            && let Ok(outcome) = serde_json::from_value::<MergeOutcome>(merge.clone())
            && (matches!(
                outcome.state,
                crate::merge_queue::MergeState::Conflict
                    | crate::merge_queue::MergeState::TestsFailed
            ) || outcome.passed_on_retry
                || outcome.tests.iter().any(|test| test.retried))
        {
            return true;
        }
        if job
            .overrun
            .as_ref()
            .and_then(|overrun| overrun["ratio"].as_f64())
            .is_some_and(|ratio| ratio > 2.0)
        {
            return true;
        }
        if let Some(estimate_minutes) = job.estimate.filter(|&minutes| minutes > 0.0) {
            let actual_s = (finished - job.started).num_milliseconds().max(0) as f64 / 1000.0;
            if actual_s > 2.0 * estimate_minutes * 60.0 {
                return true;
            }
        }
        false
    }

    fn append_facts(&self, job: &Job, time: DateTime<Utc>, context: JobContext, facts: Vec<&str>) {
        let Some(room) = self.0.parent() else { return };
        let date = time.with_timezone(&chrono::Local).date_naive();
        let entries = facts
            .into_iter()
            .map(|text| Entry {
                date,
                job: Some(context.clone()),
                text: text.into(),
                automatic: true,
            })
            .collect();
        if let Err(error) = lessons::append_entries(room, &job.agent, entries) {
            eprintln!(
                "warning: could not save lessons for job {}: {error:#}",
                job.id
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_merge_retry_keeps_the_first_attempt_in_the_session_note() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let workspace = room.workspace();
        let vault = Vault::at(room.path(), &workspace);
        if !vault.exists() {
            Vault::init(room.path(), &workspace)?;
        }
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        let config = Config::default();
        let mut job = Job::running("rt12a".into(), "claude", &config, "Land it", u32::MAX);
        job.status = Status::Blocked;
        job.finished = Some(Utc::now());
        job.error = Some("tests failed: cargo test".into());
        job.vault = Some(JobVault {
            base: None,
            checkout: true,
            changes: Vec::new(),
            checked: None,
            logged_at: None,
            shown: Vec::new(),
            pointer_lines: 0,
            pointer_tokens: 0,
            pointer_stale: 0,
            had_draft: false,
            report_off: false,
            metrics_logged: true,
            retries: 0,
            facts: Vec::new(),
            landed: false,
        });
        jobs.save(&job)?;
        fs::write(
            jobs.path(&job.id, "md")?,
            "Done: Landed it.\nWent wrong: flaky test.\nLeft: nothing\n",
        )?;
        jobs.record_vault_completion(&mut job)?;

        // What `begin_merge_retry` does to the vault record, then a retry that lands.
        next_vault_attempt(&mut job);
        assert!(!serde_json::to_string(&job)?.contains("\"retries\":0"));
        job.status = Status::Done;
        job.error = None;
        job.finished = Some(Utc::now());
        job.merge = Some(json!({"state": "accepted", "from": "a1", "to": "a1"}));
        jobs.save(&job)?;
        jobs.record_vault_completion(&mut job)?;

        let at = job
            .vault
            .as_ref()
            .and_then(|run| run.logged_at)
            .context("logged")?;
        let date = at.format("%Y-%m-%d").to_string();
        let note = fs::read_to_string(
            vault
                .root()
                .join(format!("sessions/{}/Job rt12a ({date}).md", &date[..7])),
        )?;
        let attempts = crate::vault::note::Note::parse(&note);
        assert_eq!(attempts.field("attempts"), Some("2"), "{note}");
        assert_eq!(attempts.field("outcome"), Some("merged"));
        let rows: Vec<&str> = note.lines().filter(|line| line.starts_with("| ")).collect();
        assert_eq!(rows.len(), 3, "{note}");
        assert!(
            rows[1].starts_with("| 1 |")
                && rows[1].contains("| blocked | tests failed: cargo test |")
        );
        assert!(rows[2].starts_with("| 2 |") && rows[2].contains("| merged |"));
        assert!(note.contains("> Land it\n"));
        Ok(())
    }

    #[test]
    fn a_failed_checkout_job_files_its_filled_draft_as_not_landed() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let workspace = room.workspace();
        let vault = Vault::at(room.path(), &workspace);
        if !vault.exists() {
            Vault::init(room.path(), &workspace)?;
        }
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        let mut job = Job::running("nl004".into(), "claude", &Config::default(), "Fix it", 1);
        job.status = Status::Failed;
        job.finished = Some(Utc::now());
        job.error = Some("the agent errored".into());
        job.vault = Some(JobVault {
            base: None,
            checkout: true,
            changes: Vec::new(),
            checked: None,
            logged_at: None,
            shown: Vec::new(),
            pointer_lines: 0,
            pointer_tokens: 0,
            pointer_stale: 0,
            had_draft: true,
            report_off: false,
            metrics_logged: true,
            retries: 0,
            facts: Vec::new(),
            landed: false,
        });
        jobs.save(&job)?;
        fs::write(
            jobs.path(&job.id, "md")?,
            "Done: tried.\nWent wrong: it failed.\n",
        )?;
        vault.prepare_draft(&job.id)?;
        fs::write(
            vault.root().join(format!(".drafts/{}/note.md", job.id)),
            "---\ntype: trap\nsummary: Retry logic\npaths: auto\n---\nThe retry.\n",
        )?;

        jobs.record_vault_completion(&mut job)?;

        let filed = vault.root().join("knowledge/not-landed-retry-logic.md");
        let note = crate::vault::note::Note::parse(&fs::read_to_string(&filed)?);
        assert_eq!(note.summary(), Some("Not landed: Retry logic"));
        assert!(note.list("tags").contains(&"not-landed"));
        let saved = jobs.read(&job.id)?;
        assert!(
            saved
                .warnings
                .iter()
                .any(|warning| warning.contains("knowledge/not-landed-retry-logic.md")),
            "{:?}",
            saved.warnings
        );
        assert!(
            !vault
                .root()
                .join(format!(".drafts/{}/note.md", job.id))
                .exists()
        );
        Ok(())
    }

    #[test]
    fn a_landed_merge_queues_the_notes_it_made_stale_once() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let workspace = roomia_platform::fs::canonicalize(temp.path())?;
        let git = |args: &[&str]| -> Result<String> {
            let out = crate::test_git(&workspace)
                .args(["-c", "user.name=Test", "-c", "user.email=t@example.invalid"])
                .args(args)
                .output()?;
            ensure!(out.status.success(), "git {args:?} failed");
            Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
        };
        let mut body = String::new();
        for number in 0..50 {
            body.push_str(&format!("pub fn old_{number}() {{}}\n"));
        }
        fs::create_dir_all(workspace.join("src"))?;
        fs::write(workspace.join("src/a.rs"), &body)?;
        fs::write(workspace.join(".gitignore"), ".roomia/\n")?;
        git(&["init", "--quiet", "--initial-branch=main"])?;
        git(&["add", "--all"])?;
        git(&["commit", "--quiet", "-m", "Start"])?;
        let base = git(&["rev-parse", "HEAD"])?;
        fs::create_dir_all(workspace.join(".roomia"))?;
        let room = Room::init_with_workspace(workspace.join(".roomia"), Some(&workspace))
            .context("room")?;
        let vault = Vault::init(room.path(), &workspace).context("vault")?;
        fs::write(
            vault.root().join("knowledge/how-a-works.md"),
            format!(
                "---\ntype: how\nsummary: How a works\nwriter: claude2\ncreated: 2026-12-07\n\
                 checked: {base}\npaths:\n  - src/a.rs\n---\nHow a works\n"
            ),
        )?;
        // Committed as its writer, or the vault audit takes it back.
        for args in [
            &["add", "knowledge/how-a-works.md"][..],
            &["commit", "--quiet", "-m", "Note"],
        ] {
            let done = crate::test_git(vault.root())
                .args([
                    "-c",
                    "user.name=claude2",
                    "-c",
                    "user.email=c@example.invalid",
                ])
                .args([
                    "-c",
                    "commit.gpgSign=false",
                    "-c",
                    "core.hooksPath=/dev/null",
                ])
                .args(args)
                .status()?;
            ensure!(done.success(), "vault git {args:?} failed");
        }
        for number in 0..40 {
            body.push_str(&format!("pub fn new_{number}() {{}}\n"));
        }
        fs::write(workspace.join("src/a.rs"), &body)?;
        git(&["commit", "--quiet", "-am", "Job work"])?;
        let end = git(&["rev-parse", "HEAD"])?;

        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        let mut job = Job::running("ld40a".into(), "claude", &Config::default(), "Grow a", 1);
        job.status = Status::Done;
        job.finished = Some(Utc::now());
        job.merge = Some(json!({"state": "accepted", "from": base, "to": end}));
        job.vault = Some(JobVault {
            base: Some(base.clone()),
            checkout: true,
            changes: Vec::new(),
            checked: None,
            logged_at: None,
            shown: Vec::new(),
            pointer_lines: 0,
            pointer_tokens: 0,
            pointer_stale: 0,
            had_draft: false,
            report_off: false,
            metrics_logged: true,
            retries: 0,
            facts: Vec::new(),
            landed: false,
        });
        jobs.save(&job)?;
        fs::write(jobs.path(&job.id, "md")?, "Done: grew a.\nLeft: nothing\n")?;
        jobs.record_vault_completion(&mut job)?;

        assert!(job.vault.as_ref().is_some_and(|run| run.landed));
        let queue_file = room.path().join("vault-queue.json");
        let queue: Value = serde_json::from_slice(&fs::read(&queue_file).context("queue")?)?;
        assert_eq!(queue[0]["path"], "knowledge/how-a-works.md", "{queue}");
        assert_eq!(queue[0]["job"], "ld40a");
        assert!(
            queue[0]["reason"]
                .as_str()
                .is_some_and(|reason| reason.contains("40 lines of src/a.rs changed")),
            "{queue}"
        );

        // A later record of the same job does not run the landing again.
        fs::remove_file(&queue_file)?;
        jobs.record_vault_completion(&mut job)?;
        assert!(!queue_file.exists());
        Ok(())
    }

    #[test]
    fn automatic_lessons_ignore_garden_jobs() -> Result<()> {
        use crate::vault::garden::{BATCH_REASON_PREFIX, REVIEW_REASON_PREFIX};

        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        let now = Utc::now();
        let timeout = crate::adapter::CallTimeout::Hard(Duration::from_secs(10)).into();
        for (index, (id, reason, size)) in [
            ("baseline", None, 10),
            ("garden", Some(BATCH_REASON_PREFIX), 1_000),
            ("review", Some(REVIEW_REASON_PREFIX), 1_000),
            ("ordinary", None, 10),
            ("outlier", None, 100),
        ]
        .into_iter()
        .enumerate()
        {
            seated(&jobs, id, 1)?;
            let mut job = jobs.read(id)?;
            job.outside_plan_reason = reason.map(|prefix| format!("{prefix}fixture"));
            jobs.save(&job)?;
            room.log_cost(crate::room::CostEntry {
                time: now + chrono::TimeDelta::seconds(index as i64),
                agent: "codex".into(),
                account: None,
                role: None,
                model: None,
                effort: None,
                note: None,
                input_tokens: size,
                cached_tokens: 0,
                output_tokens: size,
                seconds: size as f64,
                session: id.into(),
                job: Some(id.into()),
                metrics: Default::default(),
                session_totals: None,
            })?;

            if reason.is_some() {
                jobs.note_attempt_stop(id, &timeout);
                jobs.finish(id, Err(&timeout))?;
            } else {
                jobs.finish(id, Ok(json!({"text": "done"})))?;
            }
        }

        let median = jobs
            .lesson_job("codex", Some("ordinary"))?
            .unwrap()
            .median
            .unwrap();
        assert_eq!(median.earlier_jobs, 1);
        assert_eq!(median.input_ratio, Some(1.0));
        assert_eq!(median.output_ratio, Some(1.0));
        assert_eq!(median.time_ratio, Some(1.0));

        let review = lessons::review(room.path(), "codex", "")?;
        assert_eq!(review.groups.len(), 3);
        for group in review.groups {
            assert_eq!(group.occurrences, 1);
            assert_eq!(group.entries[0].job.as_ref().unwrap().job, "outlier");
        }
        Ok(())
    }

    #[test]
    fn automatic_lessons_record_stops_and_merge_test_outcomes() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        for id in ["timeout", "quota", "retried", "conflict", "unverified"] {
            seated(&jobs, id, 1)?;
        }
        let timeout = crate::adapter::CallTimeout::Hard(Duration::from_secs(10)).into();
        jobs.finish("timeout", Err(&timeout))?;
        let quota = crate::share_watch::ShareReached("fixture cap".into(), false).into();
        jobs.finish("quota", Err(&quota))?;

        let red = "test result: FAILED. 1 passed; 1 failed; 0 ignored";
        for (id, outcome, landed) in [
            (
                "retried",
                json!({
                    "state": "accepted", "passed_on_retry": true,
                    "tests": [{"folder": ".", "command": "cargo test", "state": "passed_on_retry",
                               "exit": 0, "retried": true}],
                }),
                true,
            ),
            (
                "conflict",
                json!({"state": "conflict", "conflicts": ["src/lib.rs"]}),
                false,
            ),
            ("unverified", json!({"state": "accepted_unverified"}), true),
        ] {
            jobs.save_reply(id, red)?;
            jobs.enter_merge(id)?;
            jobs.record_merge(id, outcome)?;
            jobs.finish_merge(id, landed, None)?;
            jobs.finish_merge(id, landed, None)?;
        }
        let review = lessons::review(room.path(), "codex", "")?;
        let facts: BTreeMap<_, _> = review
            .groups
            .iter()
            .map(|group| {
                assert_eq!(group.occurrences, 1);
                let entry = &group.entries[0];
                assert!(entry.automatic);
                (
                    entry.text.as_str(),
                    entry.job.as_ref().unwrap().job.as_str(),
                )
            })
            .collect();
        assert_eq!(
            facts,
            BTreeMap::from([
                ("Agent stopped at the timeout.", "timeout"),
                ("Agent stopped for quota.", "quota"),
                ("Merge queue tests passed on retry.", "retried"),
                (
                    "Agent reported failing tests, but the merge queue tests passed.",
                    "retried"
                ),
                ("Merge queue found a conflict.", "conflict"),
            ])
        );
        Ok(())
    }
}
