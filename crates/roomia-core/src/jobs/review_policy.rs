use super::*;
use roomia_i18n::t;

/// The first three of `total` items on one short line, and how many more there are.
pub(super) fn first_few(items: impl Iterator<Item = String>, total: usize) -> String {
    let shown: Vec<String> = items
        .take(3)
        .map(|item| {
            let line = item.split_whitespace().collect::<Vec<_>>().join(" ");
            line.chars().take(60).collect()
        })
        .collect();
    match total.saturating_sub(shown.len()) {
        0 => shown.join(", "),
        more => format!("{} and {more} more", shown.join(", ")),
    }
}

fn shown(files: &[PathBuf]) -> String {
    let names = files.iter().map(|file| file.display().to_string());
    first_few(names, files.len())
}

impl Jobs {
    /// Whether `job` may still wait for leader review, so it has not entered the merge queue
    /// yet. [`Jobs::review_reason`] decides once its commit is sealed.
    pub(super) fn may_wait_for_review(&self, job: &Job, head: Option<&str>) -> bool {
        let approved = job.reviews.last().is_some_and(|review| {
            head.is_none_or(|head| review.commit == head)
                && review
                    .verdict
                    .as_ref()
                    .is_some_and(|verdict| verdict.action == ReviewAction::Approved)
                && (!job.meeting_guest || job.user_approved(&review.commit))
        });
        if approved {
            return false;
        }
        !job.reviews.is_empty()
            || job.meeting_guest
            || self
                .0
                .parent()
                .and_then(|room| RoomPolicy::load(room).ok())
                .is_some_and(|policy| {
                    policy.merge.review != ReviewMode::None || policy.merge.auto_review
                })
    }

    /// The one place that decides whether a sealed job waits for leader review before the merge
    /// queue, and why, in one short line: the room's review rule, then the automatic reviewer.
    pub(super) fn review_reason(
        &self,
        job: &Job,
        pending: &PendingMerge,
        from: Option<&str>,
    ) -> Result<Option<String>> {
        let mut held = self.rule_reason(job, pending, from)?;
        // A guest waits even with review off. Keep the file warning alongside the reason,
        // including when a send-back or a changed commit already requires another review.
        if job.meeting_guest
            && let Some(reason) = &mut held
        {
            let worktree = &pending.worktree;
            let base = from
                .or(worktree.resolved_on(&pending.head)?)
                .unwrap_or_else(|| worktree.review_base());
            let changed = worktree.paths_between(base, &pending.head)?;
            let mut outside = worktree.undeclared(&job.paths, changed);
            outside.extend(worktree.left_out_files(&job.paths)?);
            if !outside.is_empty() {
                reason.push_str(". ");
                reason.push_str(
                    &t(
                        "jobs.guest_outside_declaration",
                        "Changed outside the declaration: {files}",
                    )
                    .replace("{files}", &shown(&outside)),
                );
            }
        }
        self.with_auto_review(job, pending, from, held)
    }

    /// The room's review rule alone. `from` is the room head a conflict was resolved on;
    /// without it the job's changes are read from the one its checkout recorded
    /// ([`crate::workspace::Worktree::resolved_on`]), else from its starting commit.
    fn rule_reason(
        &self,
        job: &Job,
        pending: &PendingMerge,
        from: Option<&str>,
    ) -> Result<Option<String>> {
        let room = self.0.parent().context("missing room")?;
        let mode = RoomPolicy::load(room)?.merge.review;
        let worktree = &pending.worktree;
        if let Some(review) = job.reviews.last() {
            let approved = review
                .verdict
                .as_ref()
                .is_some_and(|verdict| verdict.action == ReviewAction::Approved);
            if !approved {
                return Ok(Some(
                    "it already has a review, and a send-back stays in review".into(),
                ));
            }
            // The approved diff started at a room commit the branch lost since, so it left out
            // the room changes that would come back.
            if worktree.discarded(&review.base)? {
                return Ok(Some(RESTORES_DISCARDED.into()));
            }
            if review.commit == pending.head {
                // Only the user approves a guest's work: an approval that the leader or an
                // unanswered review recorded lands nothing.
                if job.meeting_guest && !job.user_approved(&pending.head) {
                    return Ok(Some(
                        "the user did not approve this commit of a meeting guest".into(),
                    ));
                }
                return Ok(None);
            }
            // After a partial approval a fix round could bring the dropped work back inside
            // the declaration, so its commit is always reviewed.
            if mode == ReviewMode::Leader
                && !job.meeting_guest
                && review.dropped.is_none()
                && job.fix_head.as_ref() == Some(&pending.head)
            {
                let changed = worktree.paths_between(&review.commit, &pending.head)?;
                let mut outside = worktree.undeclared(&job.paths, changed);
                outside.extend(worktree.left_out_files(&job.paths)?);
                return Ok((!outside.is_empty()).then(|| {
                    format!(
                        "after the approval a fix round changed, outside the declaration: {}",
                        shown(&outside)
                    )
                }));
            }
            // The approval was for the patch on work that landed differently or not at all.
            if worktree.replayed_from(&review.base) {
                return Ok(Some(without_parents(worktree).unwrap_or_else(|| {
                    "after the approval its patch was replayed, because work it started from \
                     landed with other contents"
                        .into()
                })));
            }
            return Ok(Some("the commit changed after the approval".into()));
        }
        // In every mode: the job was written on work that never landed.
        if let Some(reason) = without_parents(worktree) {
            return Ok(Some(reason));
        }
        // Before the room's review mode, which cannot waive it (#319).
        if job.meeting_guest
            && !(worktree.sealed_paths(&pending.head)?.is_empty()
                && worktree.left_out_files(&job.paths)?.is_empty()
                && worktree.deliverable_paths(&job.paths)?.is_empty())
        {
            return Ok(Some("a meeting guest changed files".into()));
        }
        if mode == ReviewMode::None {
            return Ok(None);
        }
        // Also when the declaration covers the files: the job did not make those changes.
        if worktree.restores_discarded(&pending.head)? {
            return Ok(Some(RESTORES_DISCARDED.into()));
        }
        let resolved = worktree.resolved_on(&pending.head)?;
        let from = from.or(resolved).unwrap_or_else(|| worktree.review_base());
        let changed = worktree.paths_between(from, &pending.head)?;
        if mode == ReviewMode::Always {
            return Ok((!changed.is_empty()).then(|| "review is set to always".into()));
        }
        let left_out = worktree.left_out_files(&job.paths)?;
        if changed.is_empty() && left_out.is_empty() {
            return Ok(None);
        }
        if job.paths.is_empty() && job.access.as_ref().is_none_or(JobAccess::is_empty) {
            return Ok(Some("no declared files to compare its changes with".into()));
        }
        let mut outside = worktree.undeclared(&job.paths, changed);
        outside.extend(left_out);
        if !outside.is_empty() {
            return Ok(Some(format!(
                "changed outside the declaration: {}",
                shown(&outside)
            )));
        }
        if let Some(found) = job
            .shell_deviations
            .as_ref()
            .filter(|found| found.count > 0)
        {
            return Ok(Some(format!(
                "ran commands outside expected_shell: {}",
                first_few(found.commands.iter().cloned(), found.count)
            )));
        }
        // Only these two roles have no shell; a job without a recorded role may have had one.
        if matches!(job.role.as_deref(), Some("intern" | "junior")) {
            return Ok(None);
        }
        Ok(if job.shell_free.is_some() {
            Some("shell_free: roomia cannot tell what its shell ran".into())
        } else if job.expected_shell.is_empty() {
            Some("it had a shell and no expected_shell list to compare with".into())
        } else if !job.shell_seen {
            Some(format!(
                "it had a shell and roomia did not see its commands ({})",
                job.agent
            ))
        } else {
            None
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A junior job that declared `seed.txt`, changed by `setup`, in the merge queue with a
    /// checkout that wrote `files`.
    fn sealed_job(
        room: &Room,
        id: &str,
        files: &[&str],
        setup: fn(&mut Job),
    ) -> Result<PendingMerge> {
        let jobs = Jobs::new(room);
        seated(&jobs, id, 1)?;
        let mut job = jobs.read(id)?;
        job.role = Some("junior".into());
        job.access = Some(JobAccess {
            edit: vec!["seed.txt".into()],
            ..JobAccess::default()
        });
        setup(&mut job);
        jobs.save(&job)?;
        jobs.enter_merge(id)?;
        let worktree = crate::workspace::Worktree::create(room, id)?;
        for file in files {
            let path = worktree.path.join(file);
            fs::create_dir_all(path.parent().context("parent")?)?;
            fs::write(path, "changed\n")?;
        }
        let head = worktree.seal(id, &job.paths)?;
        Ok(PendingMerge::new(worktree, head))
    }

    #[test]
    fn a_job_waits_for_review_only_when_it_left_what_it_declared() -> Result<()> {
        type Case = (
            &'static str,
            &'static [&'static str],
            fn(&mut Job),
            Option<&'static str>,
            Option<&'static str>,
        );
        let temp = tempfile::tempdir()?;
        let (room, _state) = review_room(&temp)?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        // ID, files written, what the job declared, a command it ran, why it waits.
        let cases: [Case; 11] = [
            ("inside", &["seed.txt"], |_| {}, None, None),
            (
                "deliver",
                &["seed.txt", "deliverables/report.md"],
                |_| {},
                None,
                None,
            ),
            ("idle", &[], |job| job.access = None, None, None),
            (
                "tracked",
                &[".gitignore"],
                |_| {},
                None,
                Some("outside the declaration: .gitignore"),
            ),
            (
                "leftover",
                &["extra.txt"],
                |_| {},
                None,
                Some("outside the declaration: extra.txt"),
            ),
            (
                "bare",
                &["seed.txt"],
                |job| job.access = None,
                None,
                Some("no declared files"),
            ),
            (
                "folder",
                &["src/new.rs"],
                |job| {
                    job.access = None;
                    job.paths = vec!["src/".into()];
                },
                None,
                None,
            ),
            (
                "listed",
                &["seed.txt"],
                senior,
                Some("cargo fmt --all"),
                None,
            ),
            (
                "strayed",
                &["seed.txt"],
                senior,
                Some("rm -rf target"),
                Some("outside expected_shell: rm -rf target"),
            ),
            (
                "unseen",
                &["seed.txt"],
                senior,
                None,
                Some("did not see its commands (codex)"),
            ),
            (
                "free",
                &["seed.txt"],
                |job| {
                    job.role = Some("senior".into());
                    job.shell_free = Some("bisect a failure".into());
                },
                Some("git log"),
                Some("shell_free"),
            ),
        ];
        for (id, files, setup, command, why) in cases {
            let pending = sealed_job(&room, id, files, setup)?;
            if let Some(command) = command {
                jobs.record_shell_commands(id, &[command.into()])?;
            }
            let found = waits(&jobs, id, &pending)?;
            match why {
                Some(why) => assert!(
                    found.as_deref().is_some_and(|found| found.contains(why)),
                    "{id}: {found:?}"
                ),
                None => assert_eq!(found, None, "{id}"),
            }
        }
        Ok(())
    }

    #[test]
    fn a_job_that_stayed_inside_lands_without_review() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let (room, _state) = review_room(&temp)?;
        crate::trust::set(room.path().parent().context("project")?, true)?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;

        let pending = sealed_job(&room, "inside", &["seed.txt"], |_| {})?;
        let outcome = crate::merge_queue::process(&room, &jobs, "inside", pending);

        assert!(outcome.state.landed(), "{outcome:?}");
        let job = jobs.read("inside")?;
        assert!(job.reviews.is_empty());
        assert!(job.stages.entered_merge_queue.is_some());
        Ok(())
    }

    #[test]
    fn a_meeting_guests_changes_wait_for_review_whatever_the_room_says() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let (room, _state) = review_room(&temp)?;
        crate::trust::set(&room.workspace(), true)?;
        set_review_mode(&room, "none")?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        let guest = |job: &mut Job| job.meeting_guest = true;

        let idle = sealed_job(&room, "idle", &[], guest)?;
        assert_eq!(waits(&jobs, "idle", &idle)?, None);

        // Inside its declaration, which would land without review for any other job.
        let pending = sealed_job(&room, "guest", &["seed.txt"], guest)?;
        let head = pending.head.clone();
        let outcome = crate::merge_queue::process(&room, &jobs, "guest", pending);
        assert_eq!(outcome.state, MergeState::WaitingForReview, "{outcome:?}");
        // Queuing it again asks again and lands nothing.
        let again = PendingMerge::load(&room, "guest")?;
        assert_eq!(again.head, head);
        let outcome = crate::merge_queue::process(&room, &jobs, "guest", again);
        assert_eq!(outcome.state, MergeState::WaitingForReview, "{outcome:?}");

        let review = jobs.review_diff(&room, "id guest")?;
        let receipt = review["receipt"].as_str().context("receipt")?;
        // The room lets the leader approve other jobs, but not this one.
        let refused = jobs.approve_review(&room, "guest", receipt, "fine");
        let error = refused.err().context("the leader approved a guest")?;
        assert!(error.to_string().contains("only the user"), "{error}");
        assert_eq!(jobs.read("guest")?.status, Status::Review);

        let user = Reviewer::User;
        let (_, pending, _) = jobs.approve_review_by(&room, user, "guest", receipt, "fine", &[])?;
        assert!(!jobs.needs_merge_review("guest", &pending)?);
        let outcome = crate::merge_queue::process(&room, &jobs, "guest", pending);
        assert!(outcome.state.landed(), "{outcome:?}");
        Ok(())
    }

    #[test]
    fn guest_review_names_undeclared_changes_even_with_review_off() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let (room, _state) = review_room(&temp)?;
        set_review_mode(&room, "none")?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        let pending = sealed_job(
            &room,
            "guest",
            &["seed.txt", ".gitignore", "extra.txt"],
            |job| {
                job.meeting_guest = true;
            },
        )?;
        let why = waits(&jobs, "guest", &pending)?.context("a review")?;
        assert!(why.contains("meeting guest"), "{why}");
        assert!(
            why.contains("outside the declaration: .gitignore, extra.txt"),
            "{why}"
        );
        assert!(!why.contains("seed.txt"), "{why}");
        Ok(())
    }

    #[test]
    fn an_unanswered_guest_review_keeps_its_receipt_and_has_no_verdict() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let (room, _state) = review_room(&temp)?;
        crate::trust::set(&room.workspace(), true)?;
        fs::write(
            room.path().join("room.toml"),
            "[merge]\nunanswered_review = 'land'\n",
        )?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        let pending = sealed_job(&room, "guest", &["seed.txt"], |job| {
            job.meeting_guest = true
        })?;
        assert!(waits(&jobs, "guest", &pending)?.is_some());
        let diff = jobs.review_diff(&room, "guest")?;
        let receipt = diff["receipt"].as_str().context("receipt")?;
        let answers = jobs.answer_unanswered(&room, Utc::now(), Some(Path::new("unused")))?;
        assert!(answers.is_empty(), "{answers:?}");
        let job = jobs.read("guest")?;
        assert_eq!(job.status, Status::Review);
        let review = job.reviews.last().context("a review")?;
        assert!(review.verdict.is_none());
        assert_eq!(review.receipt.as_deref(), Some(receipt));
        Ok(())
    }

    #[test]
    fn a_guests_approval_counts_only_from_the_user_and_for_its_commit() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let (room, _state) = review_room(&temp)?;
        set_review_mode(&room, "none")?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        let mut pending = sealed_job(&room, "guest", &["seed.txt"], |job| {
            job.meeting_guest = true;
        })?;
        assert!(waits(&jobs, "guest", &pending)?.is_some());

        // An approval without the user's mark, as an older roomia or an unanswered review wrote.
        let mut job = jobs.read("guest")?;
        let verdict = review_verdict(ReviewAction::Approved, "fine")?;
        let at = verdict.at;
        job.reviews.last_mut().context("a review")?.verdict = Some(verdict);
        job.status = Status::Merging;
        assert!(!job.user_approved(&pending.head));
        assert!(jobs.may_wait_for_review(&job, Some(&pending.head)));
        job.marks.set(Reviewer::Leader, &pending.head, at);
        assert!(!job.user_approved(&pending.head));
        // The user looked at the diff at another time, but did not approve it.
        let earlier = at - chrono::TimeDelta::minutes(1);
        job.marks.set(Reviewer::User, &pending.head, earlier);
        assert!(!job.user_approved(&pending.head));
        jobs.save(&job)?;
        assert!(jobs.needs_merge_review("guest", &pending)?);
        let why = waits(&jobs, "guest", &pending)?.context("a review")?;
        assert!(why.contains("only the user can approve it"), "{why}");

        let receipt = jobs.review_diff(&room, "guest")?["receipt"]
            .as_str()
            .context("receipt")?
            .to_owned();
        let user = Reviewer::User;
        let _ = jobs.approve_review_by(&room, user, "guest", &receipt, "fine", &[])?;
        assert!(!jobs.needs_merge_review("guest", &pending)?);

        // Also a fix round inside the declaration, which lands for any other job.
        set_review_mode(&room, "leader")?;
        fs::write(pending.worktree.path.join("seed.txt"), "again\n")?;
        pending.head = pending.worktree.seal("guest", &[])?;
        jobs.note_fix_head("guest", &pending.head)?;
        assert!(jobs.needs_merge_review("guest", &pending)?);
        assert!(waits(&jobs, "guest", &pending)?.is_some());
        Ok(())
    }

    /// The user approved the child on work that was then rejected: its replayed commit is another
    /// one, which they have not seen.
    #[test]
    fn a_replay_of_a_guests_approved_commit_needs_the_user_again() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let (room, _state) = review_room(&temp)?;
        let project = room.workspace();
        crate::trust::set(&project, true)?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        let start = project_git(&room, &["rev-parse", "HEAD"])?;
        let user = Reviewer::User;
        let receipt = || -> Result<String> {
            let review = jobs.review_diff(&room, "child")?;
            Ok(review["receipt"].as_str().context("receipt")?.to_owned())
        };

        let parent = sealed_job(&room, "parent", &["seed.txt", ".gitignore"], |_| {})?;
        assert!(waits(&jobs, "parent", &parent)?.is_some());
        let child = child_job(&room, "child", "own.txt")?;
        let mut job = jobs.read("child")?;
        job.meeting_guest = true;
        jobs.save(&job)?;
        set_review_mode(&room, "none")?;
        assert!(waits(&jobs, "child", &child)?.is_some());
        let (_, approved, _) =
            jobs.approve_review_by(&room, user, "child", &receipt()?, "fine", &[])?;
        let sealed = approved.head.clone();
        assert!(!jobs.needs_merge_review("child", &approved)?);

        jobs.reject_review(&room, "parent", "not wanted")?;
        let (outcome, ()) = merge_while(&room, "child", approved, || Ok(()))?;
        assert_eq!(outcome.state, MergeState::WaitingForReview, "{outcome:?}");
        assert_ne!(outcome.head.context("a head")?, sealed);
        assert_eq!(project_git(&room, &["rev-parse", "HEAD"])?, start);

        let receipt = receipt()?;
        assert!(
            jobs.approve_review(&room, "child", &receipt, "fine")
                .is_err()
        );
        let (_, pending, _) =
            jobs.approve_review_by(&room, user, "child", &receipt, "still fine", &[])?;
        let (outcome, ()) = merge_while(&room, "child", pending, || Ok(()))?;
        assert!(outcome.state.landed(), "{outcome:?}");
        assert_eq!(fs::read_to_string(project.join("own.txt"))?, "child\n");
        Ok(())
    }

    #[test]
    fn a_guest_keeps_its_restrictions_when_starting_from_saved_work() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let (room, _state) = review_room(&temp)?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        seated(&jobs, "parent", 1)?;
        jobs.record_stop(
            "parent",
            sample_stop(Utc::now()),
            Some(sample_work(&room.workspace(), "parent", 1)),
        )?;
        for (id, guest) in [("guest", true), ("ordinary", false)] {
            seated(&jobs, id, 1)?;
            let mut job = jobs.read(id)?;
            job.meeting_guest = guest;
            jobs.save(&job)?;
            jobs.record_from_saved(id, "parent")?;
            let (_, config) = jobs.conflict_author(id)?;
            assert_eq!(config.meeting_guest, guest, "{id}");
        }
        Ok(())
    }

    /// A running junior job that declared `seed.txt` and `own.txt`.
    fn declares_both(jobs: &Jobs, id: &str) -> Result<()> {
        seated(jobs, id, 2)?;
        let mut job = jobs.read(id)?;
        job.role = Some("junior".into());
        job.access = Some(JobAccess {
            edit: vec!["seed.txt".into(), "own.txt".into()],
            ..JobAccess::default()
        });
        jobs.save(&job)
    }

    /// A job started from the pending work on its files, as a call starts it, whose checkout
    /// wrote only `file`.
    fn child_job(room: &Room, id: &str, file: &str) -> Result<PendingMerge> {
        let jobs = Jobs::new(room);
        declares_both(&jobs, id)?;
        let parents = jobs.pin_parents(room, id)?;
        let worktree = crate::workspace::Worktree::create_with(room, id, None, &parents)?;
        jobs.record_parents(id, worktree.parents())?;
        fs::write(worktree.path.join(file), "child\n")?;
        let head = worktree.seal(id, &[])?;
        jobs.enter_merge(id)?;
        Ok(PendingMerge::new(worktree, head))
    }

    /// The job once its phase contains `text`; an error after a minute without it.
    fn job_in_phase(jobs: &Jobs, id: &str, text: &str) -> Result<Job> {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let job = jobs.read(id)?;
            let reached = job
                .phase
                .as_deref()
                .is_some_and(|phase| phase.contains(text));
            if reached {
                return Ok(job);
            }
            ensure!(
                Instant::now() < deadline,
                "{id} never showed {text:?}, only {:?}",
                job.phase
            );
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// Marks the job cancelled whatever its state, which ends every wait of its merge.
    fn stop_merge(jobs: &Jobs, id: &str) -> Result<()> {
        let _lock = jobs.lock()?;
        let mut job = jobs.read(id)?;
        job.status = Status::Failed;
        job.error = Some(CANCELLED_ERROR.into());
        jobs.save(&job)
    }

    /// Merges job `id` while another thread runs `act`. The merge waits for a parent without a
    /// limit, so it is stopped when `act` fails, and after two minutes in any case.
    fn merge_while<T: Send>(
        room: &Room,
        id: &str,
        pending: PendingMerge,
        act: impl FnOnce() -> Result<T> + Send,
    ) -> Result<(MergeOutcome, T)> {
        let jobs = &Jobs::new(room);
        thread::scope(|scope| {
            // Dropped once the merge is over, also by a panic, which ends the deadline's thread.
            let (running, over) = std::sync::mpsc::channel::<()>();
            scope.spawn(move || {
                let limit = Duration::from_secs(120);
                if over.recv_timeout(limit) == Err(std::sync::mpsc::RecvTimeoutError::Timeout) {
                    stop_merge(jobs, id).expect("stopping the merge at its deadline");
                }
            });
            let acting = scope.spawn(move || {
                let acted = act();
                if acted.is_err() {
                    stop_merge(jobs, id).expect("stopping the merge after a failure");
                }
                acted
            });
            let outcome = crate::merge_queue::process(room, jobs, id, pending);
            drop(running);
            Ok((outcome, acting.join().expect("acting thread")?))
        })
    }

    fn project_git(room: &Room, args: &[&str]) -> Result<String> {
        let out = crate::test_git(&room.workspace()).args(args).output()?;
        ensure!(out.status.success(), "git {args:?} failed");
        Ok(String::from_utf8(out.stdout)?.trim().to_owned())
    }

    #[test]
    fn a_job_starts_from_pending_work_on_its_files_and_lands_after_it() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let (room, _state) = review_room(&temp)?;
        let project = room.workspace();
        crate::trust::set(&project, true)?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        let start = project_git(&room, &["rev-parse", "HEAD"])?;

        let parent = sealed_job(&room, "parent", &["seed.txt"], |_| {})?;
        let child = child_job(&room, "child", "own.txt")?;
        let checkout = child.worktree.path.clone();
        assert_eq!(fs::read_to_string(checkout.join("seed.txt"))?, "changed\n");
        let job = jobs.read("child")?;
        assert_eq!(job.parents.len(), 1);
        assert_eq!(job.parents[0].job, "parent");
        assert_eq!(job.parents[0].commit, parent.head);
        assert_eq!(jobs.view(&job, 100)?["parents"][0]["job"], "parent");

        // Its own diff leaves the parent's file out, so it needs no review for it.
        assert_eq!(
            child.worktree.sealed_paths(&child.head)?,
            [PathBuf::from("own.txt")]
        );
        let base = child.worktree.review_base();
        let diff = child.worktree.review_diff(base, &child.head)?;
        assert!(
            diff.contains("own.txt") && !diff.contains("seed.txt"),
            "{diff}"
        );
        assert_eq!(waits(&jobs, "child", &child)?, None);

        // The parent lands only once the child waits for it.
        let (outcome, (job, head)) = merge_while(&room, "child", child, || {
            let job = job_in_phase(&jobs, "child", "waiting for job parent")?;
            let head = project_git(&room, &["rev-parse", "HEAD"])?;
            project_git(&room, &["merge", "--quiet", "--ff-only", &parent.head])?;
            Ok((job, head))
        })?;
        assert!(job.parent_wait.is_some(), "{:?}", job.phase);
        assert!(!job.unfinished() && !job.holds_files());
        assert_eq!(head, start, "the child landed before its parent");
        assert!(outcome.state.landed(), "{outcome:?}");
        assert_eq!(fs::read_to_string(project.join("seed.txt"))?, "changed\n");
        assert_eq!(fs::read_to_string(project.join("own.txt"))?, "child\n");
        assert!(jobs.read("child")?.parent_wait.is_none());
        Ok(())
    }

    /// A child of two pending jobs starts from a merge of their commits that the room branch
    /// never gets, so the fork from the room branch alone would count a parent's file as its own.
    #[test]
    fn each_landed_job_lists_only_its_own_files() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let (room, _state) = review_room(&temp)?;
        crate::trust::set(&room.workspace(), true)?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;

        let first = sealed_job(&room, "first", &["seed.txt"], |_| {})?;
        let second = sealed_job(&room, "second", &["extra.txt"], |job| {
            job.access = Some(JobAccess {
                edit: vec!["extra.txt".into()],
                ..JobAccess::default()
            });
        })?;
        seated(&jobs, "child", 2)?;
        let mut job = jobs.read("child")?;
        job.role = Some("junior".into());
        job.access = Some(JobAccess {
            edit: vec!["seed.txt".into(), "extra.txt".into(), "own.txt".into()],
            ..JobAccess::default()
        });
        jobs.save(&job)?;
        let parents = jobs.pin_parents(&room, "child")?;
        assert_eq!(parents.len(), 2);
        let worktree = crate::workspace::Worktree::create_with(&room, "child", None, &parents)?;
        jobs.record_parents("child", worktree.parents())?;
        fs::write(worktree.path.join("own.txt"), "child\n")?;
        let head = worktree.seal("child", &[])?;
        jobs.enter_merge("child")?;
        let child = PendingMerge::new(worktree, head);

        for (id, pending) in [("first", first), ("second", second), ("child", child)] {
            let outcome = crate::merge_queue::process(&room, &jobs, id, pending);
            assert!(outcome.state.landed(), "{id}: {outcome:?}");
        }

        for (id, own) in [
            ("first", "seed.txt"),
            ("second", "extra.txt"),
            ("child", "own.txt"),
        ] {
            let changes = reviewed::findings(&room, id, Utc::now())?
                .changes
                .context("changes")?
                .map_err(anyhow::Error::msg)?;
            let paths: Vec<&str> = changes.iter().map(|file| file.path.as_str()).collect();
            assert_eq!(paths, [own], "{id}");

            let shown = jobs.show_diff(&room, &format!("id {id}"))?;
            let diff = shown["diff"].as_str().context("diff")?;
            for file in ["seed.txt", "extra.txt", "own.txt"] {
                assert_eq!(diff.contains(file), file == own, "{id}: {diff}");
            }
        }
        Ok(())
    }

    #[test]
    fn a_diff_reply_names_the_risk_before_the_diff() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let (room, _state) = review_room(&temp)?;
        crate::trust::set(&room.workspace(), true)?;
        set_review_mode(&room, "always")?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        // A new file is sealed only when the job declared it.
        let risky = sealed_job(&room, "risky", &["app.toml"], |job| {
            job.access = Some(JobAccess {
                edit: vec!["app.toml".into()],
                ..JobAccess::default()
            });
        })?;
        let plain = sealed_job(&room, "plain", &["seed.txt"], |_| {})?;
        for (id, pending) in [("risky", &risky), ("plain", &plain)] {
            assert!(waits(&jobs, id, pending)?.is_some(), "{id}");
        }

        let shown = jobs.show_diff(&room, "id risky")?;
        assert_eq!(shown["change_risk"], "configuration: app.toml");
        let text = serde_json::to_string(&shown)?;
        assert!(
            text.find("\"change_risk\"") < text.find("\"diff\""),
            "{text}"
        );
        let other = jobs.show_diff(&room, "id plain")?;
        assert!(other.get("change_risk").is_none(), "{other}");

        // A landed job's diff comes from the project and says the same.
        let receipt = shown["receipt"].as_str().context("receipt")?;
        let (_, pending, _) = jobs.approve_review(&room, "risky", receipt, "fine")?;
        let (outcome, ()) = merge_while(&room, "risky", pending, || Ok(()))?;
        assert!(outcome.state.landed(), "{outcome:?}");
        let landed = jobs.show_diff(&room, "id risky")?;
        assert_eq!(landed["waiting"], false);
        assert_eq!(landed["change_risk"], "configuration: app.toml");
        Ok(())
    }

    fn set_review_mode(room: &Room, mode: &str) -> Result<()> {
        let path = room.path().join("room.toml");
        let mut table: toml::Table = toml::from_str(&fs::read_to_string(&path)?)?;
        table
            .entry("merge")
            .or_insert_with(|| toml::Value::Table(toml::Table::new()))
            .as_table_mut()
            .context("[merge] is a table")?
            .insert("review".into(), mode.into());
        fs::write(path, toml::to_string(&table)?)?;
        Ok(())
    }

    #[test]
    fn a_child_of_a_rejected_parent_is_replayed_without_it_and_reviewed() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let (room, _state) = review_room(&temp)?;
        let project = room.workspace();
        crate::trust::set(&project, true)?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        let start = project_git(&room, &["rev-parse", "HEAD"])?;

        let parent = sealed_job(&room, "parent", &["seed.txt", ".gitignore"], |_| {})?;
        assert!(waits(&jobs, "parent", &parent)?.is_some());
        let child = child_job(&room, "child", "own.txt")?;
        assert_eq!(jobs.read("child")?.parents.len(), 1);
        jobs.reject_review(&room, "parent", "not wanted")?;

        // Neither the rejected work nor the child that stands on it is a start for new jobs.
        declares_both(&jobs, "other")?;
        assert!(jobs.pin_parents(&room, "other")?.is_empty());

        // The review is asked for even in a room that reviews nothing.
        set_review_mode(&room, "none")?;
        let sealed = child.head.clone();
        let (outcome, ()) = merge_while(&room, "child", child, || Ok(()))?;
        assert_eq!(outcome.state, MergeState::WaitingForReview, "{outcome:?}");
        let job = jobs.read("child")?;
        assert_eq!(job.status, Status::Review);
        assert!(job.parents.is_empty() && job.parent_wait.is_none());
        let why = job.review_reason.context("a review reason")?;
        assert!(why.contains("job parent (the leader rejected it)"), "{why}");
        assert_eq!(project_git(&room, &["rev-parse", "HEAD"])?, start);

        // The checkout holds the child's change on the room branch, and nothing of the parent.
        let kept = crate::workspace::Worktree::load(&room, "child")?;
        assert_eq!(kept.base(), start);
        assert!(kept.parents().is_empty());
        let replayed = kept.sealed_head()?;
        assert_ne!(replayed, sealed);
        assert_eq!(kept.sealed_paths(&replayed)?, [PathBuf::from("own.txt")]);
        assert_eq!(fs::read_to_string(kept.path.join("seed.txt"))?, "seed\n");
        assert_eq!(fs::read_to_string(kept.path.join("own.txt"))?, "child\n");

        let review = jobs.review_diff(&room, "child")?;
        let diff = review["diff"].as_str().context("diff")?;
        assert!(
            diff.contains("own.txt") && !diff.contains("seed.txt"),
            "{diff}"
        );
        let receipt = review["receipt"].as_str().context("receipt")?;
        let (_, pending, _) = jobs.approve_review(&room, "child", receipt, "fine without it")?;
        let (outcome, ()) = merge_while(&room, "child", pending, || Ok(()))?;
        assert!(outcome.state.landed(), "{outcome:?}");
        assert_eq!(fs::read_to_string(project.join("seed.txt"))?, "seed\n");
        assert_eq!(fs::read_to_string(project.join("own.txt"))?, "child\n");
        Ok(())
    }

    #[test]
    fn a_child_is_replayed_on_a_parent_that_landed_with_other_contents() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let (room, _state) = review_room(&temp)?;
        let project = room.workspace();
        crate::trust::set(&project, true)?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        let start = project_git(&room, &["rev-parse", "HEAD"])?;

        let parent = sealed_job(&room, "parent", &["seed.txt"], |_| {})?;
        let child = child_job(&room, "child", "own.txt")?;
        fs::write(project.join("seed.txt"), "fixed\n")?;
        project_git(
            &room,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=t@example.invalid",
                "commit",
                "--quiet",
                "-am",
                "Fix the parent",
            ],
        )?;
        let fixed = project_git(&room, &["rev-parse", "HEAD"])?;
        let mut job = jobs.read("parent")?;
        job.status = Status::Done;
        job.merge = Some(
            MergeOutcome {
                state: MergeState::Accepted,
                from: Some(start),
                to: Some(fixed.clone()),
                ..MergeOutcome::default()
            }
            .to_value(),
        );
        jobs.save(&job)?;

        let (outcome, ()) = merge_while(&room, "child", child, || Ok(()))?;
        assert!(outcome.state.landed(), "{outcome:?}");
        assert!(jobs.read("child")?.reviews.is_empty());
        assert_eq!(fs::read_to_string(project.join("seed.txt"))?, "fixed\n");
        assert_eq!(fs::read_to_string(project.join("own.txt"))?, "child\n");
        // Only the replayed commit went on top; the parent's old one is not in the history.
        assert_eq!(project_git(&room, &["rev-parse", "HEAD^"])?, fixed);
        let old = ["merge-base", "--is-ancestor", &parent.head, "HEAD"];
        assert!(project_git(&room, &old).is_err());
        Ok(())
    }

    #[test]
    fn a_child_whose_patch_needs_its_cancelled_parent_ends_blocked() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let (room, _state) = review_room(&temp)?;
        crate::trust::set(&room.workspace(), true)?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        let start = project_git(&room, &["rev-parse", "HEAD"])?;

        let _parent = sealed_job(&room, "parent", &["seed.txt"], |_| {})?;
        // It rewrites the line the parent wrote, which the room branch never got.
        let child = child_job(&room, "child", "seed.txt")?;
        let sealed = child.head.clone();
        jobs.cancel("id parent")?;

        let (outcome, ()) = merge_while(&room, "child", child, || Ok(()))?;
        assert_eq!(outcome.state, MergeState::Blocked, "{outcome:?}");
        assert_eq!(outcome.conflicts, ["seed.txt"]);
        let reason = outcome.reason.context("a reason")?;
        assert!(reason.contains("job parent"), "{reason}");
        assert_eq!(project_git(&room, &["rev-parse", "HEAD"])?, start);
        let kept = crate::workspace::Worktree::load(&room, "child")?;
        assert_eq!(kept.sealed_head()?, sealed);
        assert_eq!(kept.parents().len(), 1);
        assert_eq!(fs::read_to_string(kept.path.join("seed.txt"))?, "child\n");
        jobs.finish_merge("child", false, Some(reason))?;
        assert_eq!(jobs.read("child")?.status, Status::Blocked);
        Ok(())
    }

    #[test]
    fn a_blocked_parent_keeps_its_child_waiting() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let (room, _state) = review_room(&temp)?;
        crate::trust::set(&room.workspace(), true)?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        let start = project_git(&room, &["rev-parse", "HEAD"])?;

        let _parent = sealed_job(&room, "parent", &["seed.txt"], |_| {})?;
        let child = child_job(&room, "child", "own.txt")?;
        jobs.finish_merge("parent", false, Some("the tests failed".into()))?;

        // Nothing else ends the wait, so the test cancels the child.
        let (outcome, job) = merge_while(&room, "child", child, || {
            let job = job_in_phase(&jobs, "child", "it is blocked")?;
            jobs.cancel("id child")?;
            Ok(job)
        })?;
        let reason = "waiting for job parent: it is blocked";
        assert_eq!(job.phase.as_deref(), Some(reason));
        assert_eq!(jobs.view(&job, 100)?["parent_wait"], reason);
        assert_eq!(outcome.state, MergeState::Cancelled, "{outcome:?}");
        assert_eq!(project_git(&room, &["rev-parse", "HEAD"])?, start);
        // The child's work stays, and the recovery steps name what its branch also holds.
        let kept = crate::workspace::Worktree::load(&room, "child")?;
        assert_eq!(fs::read_to_string(kept.path.join("own.txt"))?, "child\n");
        assert!(kept.recovery().contains("the work of job parent"));
        Ok(())
    }

    #[test]
    fn review_mode_and_an_approval_decide_the_rest() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let (room, _state) = review_room(&temp)?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        let review = |mode: &str| set_review_mode(&room, mode);
        // Approves the job's first review and returns the checkout.
        let approve = |id: &str| -> Result<PendingMerge> {
            let pending = sealed_job(&room, id, &[".gitignore"], |_| {})?;
            assert!(waits(&jobs, id, &pending)?.is_some());
            let receipt = jobs.review_diff(&room, id)?["receipt"]
                .as_str()
                .context("receipt")?
                .to_owned();
            let (_, pending, _) = jobs.approve_review(&room, id, &receipt, "looks good")?;
            assert_eq!(waits(&jobs, id, &pending)?, None);
            Ok(pending)
        };
        let commit = |id: &str, pending: &mut PendingMerge, file: &str| -> Result<()> {
            fs::write(pending.worktree.path.join(file), "again\n")?;
            pending.head = pending.worktree.seal(id, &[])?;
            Ok(())
        };

        review("none")?;
        let pending = sealed_job(&room, "off", &["seed.txt"], |job| job.access = None)?;
        assert_eq!(waits(&jobs, "off", &pending)?, None);
        review("always")?;
        let pending = sealed_job(&room, "all", &["seed.txt"], |_| {})?;
        assert_eq!(
            waits(&jobs, "all", &pending)?.as_deref(),
            Some("review is set to always")
        );
        review("leader")?;

        let mut pending = approve("edited")?;
        commit("edited", &mut pending, "seed.txt")?;
        assert_eq!(
            waits(&jobs, "edited", &pending)?.as_deref(),
            Some("the commit changed after the approval")
        );

        let mut pending = approve("fixed")?;
        commit("fixed", &mut pending, "seed.txt")?;
        jobs.note_fix_head("fixed", &pending.head)?;
        assert_eq!(waits(&jobs, "fixed", &pending)?, None);
        commit("fixed", &mut pending, ".gitignore")?;
        jobs.note_fix_head("fixed", &pending.head)?;
        let why = waits(&jobs, "fixed", &pending)?.context("a review")?;
        assert!(why.contains("fix round"), "{why}");
        assert!(why.contains(".gitignore"), "{why}");
        assert_eq!(jobs.view(&jobs.read("fixed")?, 100)?["review_reason"], why);
        Ok(())
    }

    #[test]
    fn a_long_list_of_names_stays_on_one_short_line() {
        let names = ["a", "b\nc", "d", "e", "f"].map(str::to_owned);
        assert_eq!(first_few(names.into_iter(), 5), "a, b c, d and 2 more");
    }
}
