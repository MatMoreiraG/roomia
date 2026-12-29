use super::*;

pub(super) fn history_job(
    jobs: &Jobs,
    id: &str,
    account: Option<&str>,
    session: Option<&str>,
    minute: i64,
) -> Result<()> {
    let mut job = Job::running(id.into(), "claude", &Config::default(), id, u32::MAX);
    job.status = Status::Done;
    job.account = account.map(str::to_owned);
    job.session = session.map(str::to_owned);
    job.started = Utc::now() - chrono::Duration::minutes(100 - minute);
    job.finished = Some(job.started + chrono::Duration::minutes(1));
    jobs.save(&job)
}

pub(super) fn seated(jobs: &Jobs, id: &str, chair: usize) -> Result<()> {
    let mut job = Job::running(id.into(), "codex", &Config::default(), "", process::id());
    job.chair = Some(chair);
    jobs.save(&job)
}

/// A job that ended blocked or parked on `chair`, with a session the retry can resume.
pub(super) fn blocked(jobs: &Jobs, id: &str, chair: usize) -> Result<()> {
    let mut job = Job::running(id.into(), "codex", &Config::default(), "", process::id());
    job.chair = Some(chair);
    job.status = Status::Blocked;
    job.session = Some("session".into());
    job.finished = Some(Utc::now());
    jobs.save(&job)
}

pub(super) fn queue(jobs: &Jobs, id: &str, agent: &str, config: &Config) -> Result<()> {
    jobs.save(&Job::queued(id.into(), agent, config, "", process::id()))
}

/// A job in `status` whose last review ended with `action`, run by `pid`.
pub(super) fn decided(
    jobs: &Jobs,
    id: &str,
    action: ReviewAction,
    status: Status,
    pid: u32,
) -> Result<()> {
    let mut job = Job::running(id.into(), "codex", &Config::default(), "", pid);
    job.status = status;
    job.reviews.push(ReviewRequest {
        base: "base".into(),
        commit: "commit".into(),
        requested: Utc::now() - chrono::TimeDelta::minutes(1),
        receipt: None,
        verdict: Some(review_verdict(action, "tighten it")?),
        dropped: None,
        followup: Default::default(),
    });
    jobs.save(&job)
}

// C13: jobs stopped at a limit.

pub(super) fn sample_stop(at: DateTime<Utc>) -> Stop {
    Stop {
        kind: StopKind::CapGuard,
        account: "claude3".into(),
        limit: "claude3 5h window cap (budgets.toml)".into(),
        reading: "claude3 is rising about 9.3 points a minute and would cross its cap \
                  before the next reading"
            .into(),
        at,
        before_or_after: BeforeOrAfter::After,
        kept_deliverables: None,
    }
}

pub(super) fn sample_work(project: &Path, id: &str, files: usize) -> SavedWork {
    SavedWork {
        branch: Some(format!("roomia/job/{id}")),
        commit: Some(format!("a1b2c3d{}", "0".repeat(33))),
        base: format!("522fac7{}", "0".repeat(33)),
        patch: Some(project.join(format!(".roomia/saved/{id}.patch"))),
        worktree: PathBuf::from(format!("/var/roomia/worktrees/{id}")),
        files: (1..=files).map(|n| format!("src/f{n}.rs")).collect(),
        diff_stat: "+214 -38".into(),
        last_progress: Some("wiring the parser into view.rs".into()),
        tokens: 6_900_000,
        seconds: 900.0,
        depth: 1,
        ..SavedWork::default()
    }
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
pub(super) fn fence_cost(job: &str, tokens: u64) -> crate::room::CostEntry {
    crate::room::CostEntry {
        role: None,
        time: Utc::now(),
        agent: "codex".into(),
        account: None,
        model: None,
        effort: None,
        note: None,
        input_tokens: tokens,
        cached_tokens: tokens / 2,
        output_tokens: tokens / 10,
        seconds: 1.5,
        session: format!("session-{job}"),
        job: Some(job.into()),
        metrics: Default::default(),
        session_totals: None,
    }
}

/// A room at `path`, enrolled so its jobs handles fence by UUID as well as by directory.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
pub(super) fn enrolled_room(path: &Path) -> Result<(Room, crate::room::RoomId)> {
    fs::create_dir(path)?;
    Room::init(path)?.enroll()?;
    fs::create_dir_all(path.join("jobs"))?;
    let room = Room::open(path)?;
    let id = room.id()?.context("room was not enrolled")?;
    Ok((room, id))
}

pub(super) fn review_room(
    temp: &tempfile::TempDir,
) -> Result<(Room, crate::state::test_state::StateHome)> {
    let dir = roomia_platform::fs::canonicalize(temp.path())?;
    let state = crate::state::test_state::StateHome::set(dir.join("state"));
    let project = dir.join("project");
    fs::create_dir(&project)?;
    let git = |args: &[&str]| -> Result<()> {
        let out = crate::test_git(&project)
            .args(["-c", "user.name=Test", "-c", "user.email=t@example.invalid"])
            .args(args)
            .output()?;
        ensure!(out.status.success(), "git {args:?} failed");
        Ok(())
    };
    fs::write(project.join(".gitignore"), ".roomia/\n")?;
    fs::write(project.join("seed.txt"), "seed\n")?;
    git(&["init", "--quiet", "--initial-branch=main"])?;
    git(&["add", "--all"])?;
    git(&["commit", "--quiet", "-m", "Start"])?;
    fs::create_dir_all(project.join(".roomia"))?;
    let room = Room::init_with_workspace(project.join(".roomia"), Some(&project))?;
    Ok((room, state))
}

pub(super) fn pending_edit(room: &Room, id: &str, body: &str) -> Result<PendingMerge> {
    let worktree = crate::workspace::Worktree::create(room, id)?;
    fs::write(worktree.path.join("seed.txt"), body)?;
    let head = worktree.seal(id, &[])?;
    Ok(PendingMerge::new(worktree, head))
}

/// Why the job waits for review, or `None` when it goes to the queue.
pub(super) fn waits(jobs: &Jobs, id: &str, pending: &PendingMerge) -> Result<Option<String>> {
    Ok(jobs
        .request_merge_review(id, pending, None)?
        .then(|| jobs.review_reason_of(id).unwrap_or_default()))
}

pub(super) fn senior(job: &mut Job) {
    job.role = Some("senior".into());
    job.expected_shell = vec!["cargo fmt*".into()];
}

/// A background job in chair 1 whose agent stopped with `reply` and one edit (#350).
pub(super) fn stopped_agent(
    room: &Room,
    jobs: &Jobs,
    id: &str,
    background: bool,
) -> Result<PendingMerge> {
    fs::create_dir_all(&jobs.0)?;
    let mut job = Job::queued(
        id.into(),
        "codex",
        &Config::default(),
        "edit the seed",
        process::id(),
    );
    job.chair = Some(1);
    job.status = Status::Running;
    job.background = Some(background);
    jobs.save(&job)?;
    jobs.save_reply(id, "Done: edited seed.txt")?;
    let pending = pending_edit(room, id, "edited\n")?;
    let base = pending.worktree.review_base();
    let diff = pending.worktree.review_diff(base, &pending.head)?;
    jobs.record_provisional(id, "Done: edited seed.txt", base, &pending.head, &diff)?;
    Ok(pending)
}
