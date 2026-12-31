use super::*;

/// One entry being worked on by the turn holder.
pub(super) struct Step<'a> {
    pub(super) room: &'a Room,
    pub(super) pending: &'a mut PendingMerge,
    pub(super) log: &'a MergeLog,
    pub(super) cancel: &'a Cancel<'a>,
    pub(super) turn: &'a Turn,
    pub(super) path: &'a Path,
    pub(super) entry: Entry,
    /// The jobs tested and landed together with this one, in queue order; none outside a batch.
    pub(super) partners: Vec<Partner>,
    pub(super) resolve: &'a ResolveConflict<'a>,
}

/// A later job of a batch (#350), from the same room as the first. Its own process waits in
/// [`wait_turn`] meanwhile.
pub(super) struct Partner {
    pub(super) pending: PendingMerge,
    pub(super) path: PathBuf,
    pub(super) entry: Entry,
    pub(super) log: MergeLog,
}

impl Partner {
    /// Its checkout with the commit it was queued with.
    pub(super) fn sealed(&self) -> (&Worktree, &str) {
        (&self.pending.worktree, self.entry.head.as_str())
    }

    pub(super) fn cancel<'a>(&'a self, room: &'a Room) -> Cancel<'a> {
        Cancel {
            room: room.path(),
            id: &self.entry.id,
            own: false,
        }
    }
}

/// A confirmed failure can stop an unchanged fix round, but can never authorize landing.
pub(super) struct FailedGate {
    commit: String,
    tests: crate::call_policy::TestPolicy,
    merge: MergePolicy,
    run: TestOutcome,
}

impl FailedGate {
    pub(super) fn new(commit: String, policy: &RoomPolicy, run: TestOutcome) -> Self {
        Self {
            commit,
            tests: policy.tests.clone(),
            merge: policy.merge.clone(),
            run,
        }
    }

    fn matches(&self, room: &Room, sha: &str, policy: &RoomPolicy, normal: &[TestCmd]) -> bool {
        if self.tests != policy.tests
            || self.merge != policy.merge
            || !self
                .run
                .commands
                .iter()
                .map(|cmd| (&cmd.folder, &cmd.command))
                .eq(policy
                    .tests
                    .quick
                    .iter()
                    .chain(normal)
                    .map(|cmd| (&cmd.folder, &cmd.command)))
        {
            return false;
        }
        // Rebuilding a merge or sealing an empty commit can change the SHA alone.
        let tree = |commit: &str| {
            git_text(
                &room.workspace(),
                &["rev-parse", "--verify", &format!("{commit}^{{tree}}")],
            )
        };
        self.commit == sha || matches!((tree(&self.commit), tree(sha)), (Ok(a), Ok(b)) if a == b)
    }
}

pub(super) enum Tested {
    /// The room branch already holds the job's work; there is nothing new to test.
    Nothing,
    /// Tests were not run; the reason says why.
    Unverified(String),
    /// A required gate could not run, so the merge is parked.
    Unavailable(String),
    Ran {
        run: TestOutcome,
        reused_from: Option<String>,
        sandboxed: bool,
        timeout: Duration,
    },
}

impl Step<'_> {
    pub(super) fn refresh_review(
        &mut self,
        jobs: &Jobs,
        paths: &[String],
    ) -> Result<Option<MergeOutcome>> {
        let head = self.pending.worktree.seal(&self.entry.id, paths)?;
        self.take_head(head)?;
        Ok(jobs
            .request_merge_review(&self.entry.id, self.pending, None)?
            .then(|| review_outcome(jobs, &self.entry.id, self.pending)))
    }

    /// Makes `head`, which the checkout holds, the commit this merge works on. Returns whether it
    /// is another one than before.
    fn take_head(&mut self, head: String) -> Result<bool> {
        let changed = head != self.entry.head;
        if changed {
            // Another process may have resolved a conflict there, which its record says.
            self.pending.worktree = Worktree::load(self.room, &self.entry.id)?;
        }
        self.entry.head.clone_from(&head);
        self.pending.head = head;
        Ok(changed)
    }

    /// Takes over the commit the checkout holds now. When it is not the one the job was queued
    /// with, with `recheck`, or when it would bring back room changes the branch discarded, the
    /// review rule decides about it like about any sealed commit, also for a job that needed no
    /// review before: the outcome is then the wait for that review. A job that has a review is
    /// always sealed and asked about again. A checkout that cannot be read is an error: taken for
    /// an unchanged one, it could land a commit nobody asked about.
    pub(super) fn adopt_head(
        &mut self,
        jobs: &Jobs,
        paths: &[String],
        recheck: bool,
    ) -> Result<Option<MergeOutcome>> {
        if jobs.has_review(&self.entry.id) {
            return self.refresh_review(jobs, paths);
        }
        let head = self.pending.worktree.sealed_head()?;
        let changed = self.take_head(head)?;
        let (worktree, head) = (&self.pending.worktree, &self.pending.head);
        // The room branch can also be reset while the job waits or is tested.
        if asks_for_review(self.room, jobs, &self.entry.id, worktree)?
            && (changed
                || recheck
                || jobs.is_meeting_guest(&self.entry.id)
                || worktree.restores_discarded(head)?)
            && jobs.request_merge_review(&self.entry.id, self.pending, None)?
        {
            return Ok(Some(review_outcome(jobs, &self.entry.id, self.pending)));
        }
        Ok(None)
    }

    pub(super) fn resolve_conflict(
        &mut self,
        policy: &RoomPolicy,
        parent: &str,
        paths: &[String],
        declared: &[String],
    ) -> Result<()> {
        self.pending.worktree.note_resolution(parent)?;
        self.entry.resolution = Some(paths.to_vec());
        self.entry
            .mark(self.path, EntryState::Resolving, None, Some(parent))?;
        self.phase("resolving merge conflict");
        let worktree = &self.pending.worktree;
        let dir = &worktree.path;
        let head = &self.pending.head;
        let resolve = || -> Result<String> {
            let branch = git_text(dir, &["symbolic-ref", "HEAD"])?;
            let output = git(dir)
                .args([
                    "-c",
                    "rerere.enabled=false",
                    "-c",
                    "user.name=Roomia",
                    "-c",
                    "user.email=roomia@localhost",
                    "merge",
                    "--no-commit",
                    "--no-edit",
                    "--no-autostash",
                    parent,
                ])
                .output()
                .context("could not start the conflict merge")?;
            let unmerged = unmerged_paths(dir)?;
            ensure!(
                output.status.code() == Some(1)
                    && git_text(dir, &["rev-parse", "--verify", "MERGE_HEAD"])? == parent
                    && !unmerged.is_empty(),
                "could not prepare the conflict in the job checkout ({})",
                String::from_utf8_lossy(&output.stderr).trim()
            );
            let text_conflicts: BTreeSet<_> = unmerged
                .into_iter()
                .filter(|path| has_merge_markers(&dir.join(path)))
                .collect();
            let prompt = format!(
                "Resolve the merge conflict in this job checkout. Conflicting files:\n{}\n\n\
                 Resolve the conflict markers while keeping both sides' intent. Edit the files \
                 in place, stage any conflicts without markers explicitly, and leave the merge \
                 commit to Roomia.",
                paths
                    .iter()
                    .map(|path| format!("- {path:?}"))
                    .collect::<Vec<_>>()
                    .join("\n")
            );
            // The job holds no chair while it merges (#318): take one for the resolver.
            let jobs = Jobs::new(self.room);
            jobs.seat_resolver(&self.entry.id)?;
            let called = (self.resolve)(self.room, &self.entry.id, &policy.merge, &prompt);
            let freed = jobs.unseat_resolver(&self.entry.id);
            called?;
            freed?;
            // The resolver could write the checkout's Git admin folder: check it before Git
            // runs there again.
            worktree.verify_git()?;
            ensure!(!self.cancel.requested(), "job cancelled");
            ensure!(
                git_text(dir, &["symbolic-ref", "HEAD"])? == branch
                    && git_text(dir, &["rev-parse", "HEAD"])? == *head
                    && git_text(dir, &["rev-parse", "--verify", "MERGE_HEAD"])? == parent,
                "the resolution call changed the Git merge state"
            );
            worktree.ensure_no_untracked_files(&[])?;
            let unstaged = unmerged_paths(dir)?;
            let unresolved: Vec<_> = unstaged
                .difference(&text_conflicts)
                .map(|path| path.display().to_string())
                .collect();
            ensure!(
                unresolved.is_empty(),
                "stage resolutions for conflicts without markers: {}",
                unresolved.join(", ")
            );
            git_text(dir, &["add", "-u", "--", "."])?;
            ensure_no_conflict_markers(dir)?;
            let tree = git_text(dir, &["write-tree"])?;
            let resolved = git_text(
                dir,
                &[
                    "-c",
                    "user.name=Roomia",
                    "-c",
                    "user.email=roomia@localhost",
                    "commit-tree",
                    &tree,
                    "--no-gpg-sign",
                    "-p",
                    parent,
                    "-p",
                    head,
                    "-m",
                    &workspace::merge_subject(&self.entry.id),
                ],
            )?;
            git_text(dir, &["merge", "--quit"])?;
            git_text(dir, &["update-ref", "HEAD", &resolved, head])?;
            worktree.seal(&self.entry.id, declared)
        };
        let resolved = match resolve() {
            Ok(resolved) => resolved,
            Err(error) => {
                worktree
                    .verify_git()
                    .and_then(|()| abort_conflict(dir, head, parent))
                    .with_context(|| format!("{error:#}; could not abort the conflict merge"))?;
                return Err(error);
            }
        };
        self.log
            .line(format!("conflict resolution produced {resolved}"));
        self.pending.head = resolved.clone();
        self.entry.head = resolved;
        self.entry.mark(self.path, EntryState::Queued, None, None)
    }

    pub(super) fn outside(&self, previous: &Value) -> Option<OutsideLanding> {
        let source = self.pending.worktree.merge_source();
        landed_outside::detect(
            self.room,
            &self.entry.id,
            &self.pending.head,
            Some(&source),
            Some(previous),
        )
    }

    pub(super) fn keep_deliverables(&self, deliverables: &[PathBuf]) -> Result<Option<String>> {
        keep_deliverables(
            self.room,
            &self.pending.worktree,
            &self.entry.id,
            self.log,
            deliverables,
        )
    }

    fn progress(&self) -> GateProgress<'_> {
        GateProgress {
            room: self.room,
            log: self.log,
            cancel: self.cancel,
            partners: &self.partners,
        }
    }

    pub(super) fn phase(&self, phase: &str) {
        self.progress().phase(phase);
    }

    /// The job and those it is in a batch with, in queue order.
    pub(super) fn ids(&self) -> Vec<&str> {
        self.progress().ids().collect()
    }

    /// Adds a line to the merge log of the job, and of those it is in a batch with.
    pub(super) fn line(&self, text: impl AsRef<str>) {
        self.progress().line(text.as_ref());
    }

    /// The job was cancelled, or one it is in a batch with was, or left the queue.
    pub(super) fn stopped(&self) -> bool {
        self.progress().stopped()
    }

    /// The paths changed by the job, and by those it is in a batch with.
    fn changed_paths(&self) -> Result<Vec<PathBuf>> {
        let mut changed = self.pending.worktree.changed_paths(&self.pending.head)?;
        for Partner { pending, .. } in &self.partners {
            changed.extend(pending.worktree.changed_paths(&pending.head)?);
        }
        if !self.partners.is_empty() {
            changed.sort();
            changed.dedup();
        }
        Ok(changed)
    }

    pub(super) fn test(&self, policy: &RoomPolicy, sha: &str) -> Result<Tested> {
        let make_unverified = |reason: &str| {
            if self.entry.must_test {
                Tested::Unavailable(format!(
                    "{reason}; the job needs a verified gate after the batch failed; nothing landed"
                ))
            } else {
                Tested::Unverified(format!("{reason}; landed without tests"))
            }
        };
        let mut no_normal = None;
        let changed = if policy.tests.command.trim().is_empty() && policy.tests.folders.is_empty() {
            no_normal = Some(make_unverified("no test command is configured in [tests]"));
            Vec::new()
        } else {
            let changed = self.changed_paths()?;
            if policy.merge.skip_docs_tests
                && !self.entry.must_test
                && self
                    .pending
                    .worktree
                    .candidate_documentation_only(&changed, sha)?
            {
                no_normal = Some(Tested::Unverified(DOCUMENTATION_ONLY.into()));
            }
            changed
        };
        if policy.tests.quick.is_empty()
            && let Some(outcome) = no_normal
        {
            return Ok(outcome);
        }
        if !trust::is_trusted(self.room)? {
            if self.entry.must_test {
                return Ok(make_unverified(&format!(
                    "the workspace is not trusted. {}",
                    trust::notice(self.room)
                )));
            }
            return Ok(Tested::Unverified(format!(
                "the workspace is not trusted, so the test commands did not run; landed without \
                 tests. {}",
                trust::notice(self.room)
            )));
        }
        let checkout = workspace::integration_checkout(self.room)?;
        checkout.checkout(sha)?;
        for line in checkout.prune_build(workspace::build_cache::INTEGRATION_BUILD_CAP) {
            self.line(line);
        }
        let (mut cmds, closure_note, covered) = if no_normal.is_none() {
            test_runner::plan_with_closure(self.room, &policy.tests, checkout.path(), &changed)
        } else {
            Default::default()
        };
        if cmds.is_empty() {
            no_normal.get_or_insert_with(|| {
                make_unverified("no test command is configured in [tests] for the changed paths")
            });
        }
        if policy.tests.quick.is_empty()
            && let Some(outcome) = no_normal
        {
            return Ok(outcome);
        }
        // A quick command also listed in the normal plan counts toward verification.
        // The root folder is "." in quick checks and empty in the normal plan.
        cmds.retain(|cmd| {
            !policy.tests.quick.iter().any(|quick| {
                quick.command == cmd.command
                    && Path::new(".").join(&quick.folder) == Path::new(".").join(&cmd.folder)
            })
        });
        if self.partners.is_empty()
            && !self.entry.must_test
            && self.entry.probe.is_none()
            && policy.check.enabled
            && let Some(failed) = &self.pending.failed_gate
            && failed.matches(self.room, sha, policy, &cmds)
        {
            self.line(format!(
                "same tree and test plan as {}; reusing the failed gate",
                failed.commit
            ));
            return Ok(Tested::Ran {
                run: failed.run.clone(),
                reused_from: Some(failed.commit.clone()),
                sandboxed: policy.merge.sandbox_tests,
                timeout: policy.merge.test_timeout,
            });
        }
        let plan = test_runner::CommandPlan {
            quick: &policy.tests.quick,
            normal: &cmds,
            quick_timeout: policy.tests.quick_timeout,
            defer_unavailable: false,
            probe: self.entry.probe.as_ref(),
        };
        let mut tested = self.progress().run(
            policy,
            checkout.path(),
            sha,
            plan,
            closure_note.as_deref(),
            &covered,
        );
        if let Tested::Ran { run, .. } = &mut tested {
            run.covered = covered;
            if run.is_passed()
                && let Some(outcome) = no_normal
            {
                return Ok(outcome);
            }
        }
        Ok(tested)
    }

    /// The outcome fields that come from the test step.
    pub(super) fn tested(
        &self,
        state: MergeState,
        reason: String,
        tested: &Tested,
        policy: &RoomPolicy,
    ) -> MergeOutcome {
        test_outcome(state, reason, tested, policy)
    }
}

/// Test progress shared by a job's pre-queue run and a candidate's gate.
struct GateProgress<'a> {
    room: &'a Room,
    log: &'a MergeLog,
    cancel: &'a Cancel<'a>,
    partners: &'a [Partner],
}

impl<'a> GateProgress<'a> {
    fn ids(&self) -> impl Iterator<Item = &'a str> + use<'a> {
        std::iter::once(self.cancel.id).chain(
            self.partners
                .iter()
                .map(|partner| partner.entry.id.as_str()),
        )
    }

    fn phase(&self, phase: &str) {
        let jobs = Jobs::new(self.room);
        for id in self.ids() {
            let _ = jobs.set_phase(id, phase);
        }
    }

    fn line(&self, text: &str) {
        self.log.line(text);
        for partner in self.partners {
            partner.log.line(text);
        }
    }

    fn raw(&self, text: &str) {
        self.log.raw(text);
        for partner in self.partners {
            partner.log.raw(text);
        }
    }

    fn stopped(&self) -> bool {
        self.cancel.requested()
            || self
                .partners
                .iter()
                .any(|partner| partner.cancel(self.room).requested() || !partner.path.exists())
    }

    fn run(
        &self,
        policy: &RoomPolicy,
        checkout: &Path,
        subject: &str,
        plan: test_runner::CommandPlan<'_>,
        closure_note: Option<&str>,
        covered: &[CoveredCmd],
    ) -> Tested {
        let sandbox = if policy.merge.sandbox_tests {
            match platform::test_sandbox(self.room, checkout) {
                Ok(sandbox) => Some(sandbox),
                Err(error) => {
                    let reason = format!(
                        "Test sandbox unavailable ({error:#}). Tests skipped; the merge is \
                         parked and nothing landed. Fix the sandbox and run `roomia merge retry`"
                    );
                    self.line(&reason);
                    return Tested::Unavailable(reason);
                }
            }
        } else {
            None
        };
        let quick_count = plan.quick.len();
        let count = quick_count + plan.normal.len();
        let quick_note = if quick_count == 0 {
            String::new()
        } else {
            format!("; {quick_count} quick")
        };
        self.line(&format!(
            "testing {subject} in {} ({count} command{}, sandbox {}{quick_note}{})",
            checkout.display(),
            if count == 1 { "" } else { "s" },
            if sandbox.is_some() { "on" } else { "off" },
            closure_note
                .map(|note| format!("; {note}"))
                .unwrap_or_default(),
        ));
        for skipped in covered {
            self.line(&skipped.line());
        }
        let admission = policy.admission.gate(self.room.path()).map(|gate| {
            if plan.defer_unavailable {
                // The pre-queue run has its own slots, memory wait and CPU share.
                admission::Gate {
                    dir: self.room.path().join("quick-admission"),
                    max_parallel: 2,
                    yields: true,
                    ..gate
                }
            } else {
                gate
            }
        });
        if let Some(gate) = &admission {
            self.hold_gate_for_memory(gate);
        }
        let opts = RunOpts {
            timeout: policy.merge.test_timeout,
            // The digest a fix round gets says the failure is not flaky, so it needs both runs.
            retry_failed: policy.merge.retry_failed_test || policy.check.enabled,
            kill_pause: test_runner::KILL_PAUSE,
            env: policy.tests.env.clone(),
            tail_lines: LOG_TAIL_LINES,
            admission,
            gate_test_threads: policy.merge.gate_test_threads,
        };
        let jobs = Jobs::new(self.room);
        let quick_timeout = plan.quick_timeout;
        let records = jobs.gate_records(self.ids());
        let run = test_runner::run_plan(
            checkout,
            plan,
            &opts,
            sandbox
                .as_ref()
                .map(|wrap| wrap as &dyn Fn(Command) -> Command),
            || self.stopped(),
            |cmd| {
                self.phase(&testing_phase(cmd));
                for id in self.ids() {
                    let _ = jobs.record_test_command_started(
                        id,
                        &cmd.folder,
                        &cmd.command,
                        opts.admission.is_some(),
                    );
                }
            },
            |cmd| {
                for id in self.ids() {
                    let _ = jobs.record_test_command_finished(id, &cmd.folder, &cmd.command);
                }
            },
            |reason| self.phase(reason),
        );
        drop(records);
        self.phase("merging");
        for command in &run.commands {
            if let Some(first) = &command.first_failure {
                self.line("first run failed:");
                self.raw(first);
            }
            self.line(&format!(
                "$ {} (in {}): {}{}{}{}",
                command.command,
                display_folder(&command.folder),
                state_name(command.state),
                command
                    .status
                    .map(|code| format!(", exit {code}"))
                    .unwrap_or_default(),
                if command.retried { ", retried" } else { "" },
                command
                    .skip_reason
                    .as_deref()
                    .map(|reason| format!(" ({reason})"))
                    .unwrap_or_default(),
            ));
            self.raw(&command.excerpt);
        }
        let timeout = if run
            .commands
            .iter()
            .take(quick_count)
            .any(|command| command.timed_out)
        {
            quick_timeout
        } else {
            opts.timeout
        };
        Tested::Ran {
            reused_from: None,
            sandboxed: sandbox.is_some()
                && run
                    .commands
                    .iter()
                    .any(|command| command.state != TestState::Skipped || command.status.is_some()),
            run,
            timeout,
        }
    }

    /// Holds this gate while free memory is under [`test_runner::GATE_MEM_FLOOR`] and another
    /// gate holds a slot (issue 245), with no time limit (#431); a cancel ends the wait. The
    /// parallel cap is not polled here: `admission::acquire_slot` takes the slot under the
    /// ledger lock when the run starts, so gates cannot pass the count before any of them
    /// registers (issue 268).
    fn hold_gate_for_memory(&self, gate: &admission::Gate) {
        let mut noted = false;
        while !self.stopped()
            && hold_gate(
                roomia_platform::memory::available(),
                test_runner::GATE_MEM_FLOOR,
                admission::gate_slots(gate),
            )
        {
            if !noted {
                noted = true;
                self.line("holding the gate: low free memory while another gate runs");
            }
            self.phase(&format!(
                "{}: under {} MB free while another gate runs",
                admission::MEMORY_WAIT,
                test_runner::GATE_MEM_FLOOR >> 20
            ));
            thread::sleep(MEM_HOLD_SLEEP);
        }
    }
}

/// Tests the sealed job without taking a queue entry or an integration checkout.
pub(super) fn quick_before_queue(
    room: &Room,
    pending: &PendingMerge,
    log: &MergeLog,
    cancel: &Cancel<'_>,
    policy: &RoomPolicy,
) -> Result<Option<MergeOutcome>> {
    let cancelled = "cancelled during quick checks before queuing; nothing landed";
    let progress = GateProgress {
        room,
        log,
        cancel,
        partners: &[],
    };
    if progress.stopped() {
        return Ok(Some(MergeOutcome::new(MergeState::Cancelled, cancelled)));
    }
    if !trust::is_trusted(room)? {
        return Ok(None);
    }
    let worktree = &pending.worktree;
    ensure!(
        worktree.sealed_head()? == pending.head,
        "the sealed job checkout changed before quick checks"
    );
    progress.phase("quick checks before queuing");
    let tested = progress.run(
        policy,
        &worktree.path,
        &format!("job checkout {} before queuing", pending.head),
        test_runner::CommandPlan {
            quick: &policy.tests.quick,
            normal: &[],
            quick_timeout: policy.tests.quick_timeout,
            defer_unavailable: true,
            probe: None,
        },
        None,
        &[],
    );
    if progress.stopped() {
        return Ok(Some(test_outcome(
            MergeState::Cancelled,
            cancelled.into(),
            &tested,
            policy,
        )));
    }
    let (state, reason) = match &tested {
        Tested::Unavailable(reason) => (MergeState::Parked, reason.clone()),
        Tested::Ran { run, .. } if run.state == TestState::Failed => (
            MergeState::TestsFailed,
            out_of_memory_reason(run, cancel.id).unwrap_or_else(|| {
                if run.killed() {
                    "a quick check was killed by SIGKILL on the job checkout; nothing landed".into()
                } else {
                    "a quick check failed on the job checkout; nothing landed".into()
                }
            }),
        ),
        _ => {
            ensure!(
                worktree.sealed_head()? == pending.head,
                "the sealed job checkout changed during quick checks"
            );
            return Ok(None);
        }
    };
    Ok(Some(test_outcome(state, reason, &tested, policy)))
}

/// The outcome fields that come from a test run.
fn test_outcome(
    state: MergeState,
    reason: String,
    tested: &Tested,
    policy: &RoomPolicy,
) -> MergeOutcome {
    let mut outcome = MergeOutcome::new(state, reason);
    if let Tested::Ran {
        run,
        sandboxed,
        timeout,
        ..
    } = tested
    {
        if policy.check.enabled && !run.out_of_memory() && !run.killed() {
            outcome.check = Some(check::from_outcome(run, policy.check.error_lines, *timeout));
        }
        outcome.sandboxed = *sandboxed;
        outcome.skipped.clone_from(&run.covered);
        outcome.tests = run
            .commands
            .iter()
            .map(|command| TestSummary {
                folder: command.folder.clone(),
                command: command.command.clone(),
                state: state_name(command.state).into(),
                exit: command.status,
                retried: command.retried,
                counts: command.counts.map(|counts| counts.to_string()),
                reason: command.skip_reason.clone(),
            })
            .collect();
        outcome.counts = run.counts.map(|counts| counts.to_string());
        outcome.passed_on_retry = run.is_passed() && run.state == TestState::PassedOnRetry;
        if !run.is_passed() {
            let failing = run
                .commands
                .iter()
                .filter(|command| {
                    !matches!(
                        command.state,
                        TestState::Passed | TestState::PassedOnRetry | TestState::Skipped
                    )
                })
                .map(|command| command.excerpt.trim_end())
                .filter(|text| !text.is_empty())
                .collect::<Vec<_>>()
                .join("\n");
            let (excerpt, truncated) = excerpt(&failing, policy.merge.excerpt_lines);
            outcome.excerpt = excerpt;
            outcome.excerpt_truncated = truncated;
        }
        outcome.tests_run = run
            .commands
            .iter()
            .filter(|command| command.state != TestState::Skipped)
            .map(|command| command.counts.map(|counts| counts.passed + counts.failed))
            .sum();
    } else if matches!(tested, Tested::Unverified(_) | Tested::Unavailable(_)) {
        outcome.tests_run = Some(0);
    }
    if outcome.tests_run == Some(0) {
        outcome.say_no_tests_ran();
    }
    outcome
}

/// Copies the job's untracked deliverables to the room before the checkout can be cleaned,
/// and records which ones were kept. Returns the note, if any file was copied. An error
/// means a copy failed, so the checkout must stay.
pub(super) fn keep_deliverables(
    room: &Room,
    worktree: &Worktree,
    id: &str,
    log: &MergeLog,
    deliverables: &[PathBuf],
) -> Result<Option<String>> {
    let kept = worktree.keep_deliverables(room, deliverables)?;
    if kept.is_empty() {
        return Ok(None);
    }
    let files: Vec<String> = kept
        .iter()
        .map(|(file, copy)| format!("{} as {}", file.display(), copy.display()))
        .collect();
    let note = format!(
        "kept files the room branch does not hold: {}",
        files.join(", ")
    );
    if let Err(error) = Jobs::new(room).add_changes(id, &note) {
        log.line(format!("could not record the kept files: {error:#}"));
    }
    Ok(Some(note))
}

pub(super) fn previous_outcome(jobs: &Jobs, id: &str, state: &str) -> Value {
    jobs.merge_value(id)
        .unwrap_or_else(|| serde_json::json!({"state": state}))
}

/// The state and the reason of work that landed after `tested`.
pub(super) fn landing_after(tested: &Tested) -> (MergeState, String) {
    match tested {
        Tested::Nothing => (
            MergeState::Accepted,
            "the room branch already holds the job's work".to_owned(),
        ),
        // A sandbox failure stops the merge and never reaches the landing.
        Tested::Unverified(reason) | Tested::Unavailable(reason) => {
            (MergeState::AcceptedUnverified, reason.clone())
        }
        Tested::Ran { run, .. } => {
            debug_assert!(
                run.is_passed(),
                "a non-passing or skipped test run must never land: {run:?}"
            );
            (
                MergeState::Accepted,
                if run.state == TestState::PassedOnRetry {
                    "tests passed on retry; landed".to_owned()
                } else {
                    "tests passed; landed".to_owned()
                },
            )
        }
    }
}

/// `job a`, `jobs a and b` or `jobs a, b and c`.
pub(super) fn job_list(ids: &[&str]) -> String {
    match ids {
        [] => "no job".into(),
        [only] => format!("job {only}"),
        [first @ .., last] => format!("jobs {} and {last}", first.join(", ")),
    }
}

#[cfg(test)]
#[cfg(unix)]
mod tests;
