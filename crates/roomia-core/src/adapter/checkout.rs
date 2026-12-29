use super::{Turn, WorktreeSealFailed};
use crate::call_policy::RoomPolicy;
use crate::jobs;
use crate::jobs::Jobs;
use crate::merge_queue;
use crate::platform;
use crate::room::Room;
use crate::test_runner;
use crate::vault::Vault;
use crate::workspace::Worktree;
use anyhow::Context;
use anyhow::Result;
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

/// Moves the notes the agent left in the checkout's outbox into the vault drafts right before
/// a seal (see `vault/outbox.rs`). A failure only warns: the outbox stays excluded from Git.
fn harvest_outbox(vault: &Vault, job: &str, worktree: &Worktree) {
    if let Err(error) = vault.harvest_outbox(job, &worktree.path) {
        eprintln!("Warning: could not harvest the outbox of job {job}: {error:#}");
    }
}

/// The longest one `[merge] format` command may run.
const FORMAT_TIMEOUT: Duration = Duration::from_secs(60);

/// Runs the `[merge] format` commands in the checkout of `job` before its work is sealed (#377),
/// keeping only what they change in the job's own files. A command that cannot run, fails or
/// times out leaves a warning and the work as the agent left it. An error means the checkout
/// could not be put back, so nothing may be sealed.
fn format_checkout(room: &Room, jobs: &Jobs, job: &str, worktree: &Worktree) -> Result<()> {
    let warn = |text: String| {
        eprintln!("Warning: {text}");
        if let Err(error) = jobs.append_warning(job, text) {
            eprintln!("Warning: could not record the warning of job {job}: {error:#}");
        }
    };
    let policy = match RoomPolicy::load(room.path()) {
        Ok(policy) => policy,
        Err(error) => {
            warn(format!(
                "`[merge] format` did not run: {}",
                first_line(&format!("{error:#}"))
            ));
            return Ok(());
        }
    };
    let commands = &policy.merge.format;
    // An approved commit lands exactly as reviewed; a revert is roomia's own commit. A checkout
    // that fails the tamper checks is left to the seal, which reports it.
    if commands.is_empty()
        || jobs.is_revert(job)
        || jobs.review_approved_at(job).is_some()
        || worktree.verify_git().is_err()
    {
        return Ok(());
    }
    let not_run = |reason: String| {
        format!(
            "`[merge] format` command `{}` did not run: {reason}",
            commands[0]
        )
    };
    let before = match worktree.before_format() {
        Ok(Some(before)) => before,
        Ok(None) => return Ok(()),
        Err(error) => {
            warn(not_run(first_line(&format!("{error:#}"))));
            return Ok(());
        }
    };
    // The same trust, sandbox and environment as the gate's test commands.
    if !crate::trust::is_trusted(room)? {
        warn(not_run(crate::trust::notice(room)));
        return Ok(());
    }
    let sandbox = if policy.merge.sandbox_tests {
        match platform::test_sandbox(room, &worktree.path) {
            Ok(sandbox) => Some(sandbox),
            Err(error) => {
                warn(not_run(first_line(&format!(
                    "test sandbox unavailable ({error:#})"
                ))));
                return Ok(());
            }
        }
    } else {
        None
    };
    let opts = test_runner::RunOpts {
        timeout: FORMAT_TIMEOUT,
        retry_failed: false,
        env: policy.tests.env.clone(),
        tail_lines: merge_queue::LOG_TAIL_LINES,
        gate_test_threads: policy.merge.gate_test_threads,
        ..Default::default()
    };
    let mut failure = None;
    for command in commands {
        let cmd = test_runner::TestCmd {
            folder: PathBuf::new(),
            command: command.clone(),
        };
        let run = test_runner::run_cancellable(
            &worktree.path,
            &[cmd],
            &opts,
            sandbox
                .as_ref()
                .map(|wrap| wrap as &dyn Fn(Command) -> Command),
            || jobs::cancellable() && jobs::check_cancelled().is_err(),
        );
        if !run.is_passed() {
            let error = match run.commands.first() {
                Some(ran) if ran.timed_out => {
                    format!("timed out after {} s", FORMAT_TIMEOUT.as_secs())
                }
                Some(ran) if !ran.excerpt.trim().is_empty() => first_line(&ran.excerpt),
                Some(ran) => ran
                    .status
                    .map_or_else(|| "failed".into(), |code| format!("exit {code}")),
                None => "cancelled".into(),
            };
            failure = Some(format!(
                "`[merge] format` command `{command}` failed, so the formatting was discarded: \
                 {error}"
            ));
            break;
        }
    }
    worktree
        .after_format(&before, failure.is_some())
        .context("could not restore the files after `[merge] format`")?;
    if let Some(failure) = failure {
        warn(failure);
    }
    Ok(())
}

fn first_line(text: &str) -> String {
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or_default()
        .to_owned()
}

/// Commits what the agent left in the checkout of `job` and shows it to the leader. Returns the
/// job head.
pub(super) fn seal_turn(
    room: &Room,
    jobs: &Jobs,
    job: &str,
    vault: &Vault,
    worktree: &Worktree,
    turn: &Turn,
) -> Result<String> {
    let paths = jobs.declared_paths(job);
    harvest_outbox(vault, job, worktree);
    format_checkout(room, jobs, job, worktree).context(WorktreeSealFailed)?;
    let head = worktree.seal(job, &paths).context(WorktreeSealFailed)?;
    record_provisional(jobs, job, worktree, &turn.text, &head);
    Ok(head)
}

/// Lets the leader read what the agent left as soon as it stops, before the merge queue (#350).
/// A failure only warns: the job goes on to the queue either way.
fn record_provisional(jobs: &Jobs, job: &str, worktree: &Worktree, reply: &str, head: &str) {
    let base = worktree.review_base();
    let recorded = worktree
        .review_diff(base, head)
        .and_then(|diff| jobs.record_provisional(job, reply, base, head, &diff));
    if let Err(error) = recorded {
        eprintln!("Warning: could not save the provisional result of job {job}: {error:#}");
    }
}

/// A call that may have ended at a limit (C13): what [`StoppedRun::stop`] needs to save the
/// work and record the stop.
#[derive(Clone, Copy)]
pub(super) struct StoppedRun<'a> {
    pub(super) room: &'a Room,
    pub(super) jobs: &'a Jobs,
    pub(super) job: &'a str,
    pub(super) worktree: Option<&'a Worktree>,
    pub(super) account: &'a str,
    pub(super) tokens: u64,
    pub(super) seconds: f64,
}

impl StoppedRun<'_> {
    /// When `error` is a stop at a limit (a cap guard, a provider window after work, the hard
    /// token cap), saves the job's work in its checkout, records the `stop` and `work` records,
    /// and makes sure no other agent is tried in its place. Returns the error either way. A
    /// failed save is a warning: the checkout is kept, and the stop is still recorded.
    pub(super) fn stop(
        &self,
        error: anyhow::Error,
        did_work: bool,
        deliverables: Option<String>,
    ) -> anyhow::Error {
        let Some(mut stop) = jobs::Stop::from_error(&error, self.account, did_work) else {
            return error;
        };
        jobs::update_cli(|cli| cli.retry_safe = false);
        let work =
            self.worktree
                .and_then(|worktree| match worktree.save_stop(self.room, self.job) {
                    Ok(mut work) => {
                        work.tokens = self.tokens;
                        work.seconds = self.seconds;
                        Some(work)
                    }
                    Err(save) => {
                        let _ = self.jobs.append_warning(
                            self.job,
                            format!("could not save the work of the stopped job: {save:#}"),
                        );
                        None
                    }
                });
        let error = if let Some(files) = &deliverables {
            error.context(format!(
                "Job stopped at the hard token cap with deliverables kept on disk ({files})"
            ))
        } else if stop.kind == jobs::StopKind::HardTokenCap
            && let Some(branch) = work.as_ref().and_then(|work| work.branch.as_deref())
        {
            error.context(format!(
                "Job stopped at the hard token cap with work saved on {branch}"
            ))
        } else {
            error
        };
        stop.kept_deliverables = deliverables;
        if let Err(record) = self.jobs.record_stop(self.job, stop, work) {
            return error.context(format!("could not record the stop: {record:#}"));
        }
        error
    }
}

#[cfg(test)]
#[cfg(unix)]
mod tests {
    use super::*;
    use crate::adapter::Config;
    use crate::adapter::test_support::*;
    use chrono::Utc;
    use serde_json::Value;
    use serde_json::json;
    use std::fs;

    /// A job in its own checkout that edited `a.txt` and left `b.txt` alone, in a trusted room.
    #[cfg(unix)]
    struct FormatFixture {
        _temp: tempfile::TempDir,
        room: Room,
        jobs: Jobs,
        job: String,
        worktree: Worktree,
    }

    #[cfg(unix)]
    impl FormatFixture {
        fn new(format: &str) -> Result<Self> {
            let temp = tempfile::tempdir()?;
            let project = roomia_platform::fs::canonicalize(temp.path())?;
            init_git_repo(&project)?;
            for file in ["a.txt", "b.txt"] {
                fs::write(project.join(file), "seed\n")?;
            }
            for args in [
                &["add", "a.txt", "b.txt"][..],
                &["commit", "-m", "seed"][..],
            ] {
                let status = Command::new("git")
                    .args(args)
                    .current_dir(&project)
                    .status()?;
                anyhow::ensure!(status.success(), "git {args:?} failed");
            }
            let room = Room::init(&project)?;
            crate::trust::set(&project, true)?;
            fs::write(
                room.path().join("room.toml"),
                format!("[merge]\nsandbox_tests = false\n{format}\n"),
            )?;
            let jobs = Jobs::new(&room);
            let record = jobs.start(&room, "codex", &Config::default(), "edit", json!({}))?;
            let job = record["id"].as_str().context("job id")?.to_owned();
            let worktree = Worktree::create(&room, &job)?;
            fs::write(worktree.path.join("a.txt"), "job\n")?;
            Ok(Self {
                _temp: temp,
                room,
                jobs,
                job,
                worktree,
            })
        }

        fn format_and_seal(&self) -> Result<String> {
            format_checkout(&self.room, &self.jobs, &self.job, &self.worktree)?;
            self.worktree.seal(&self.job, &[])
        }

        fn read(&self, file: &str) -> Result<String> {
            Ok(fs::read_to_string(self.worktree.path.join(file))?)
        }

        fn record(&self) -> Result<Value> {
            Ok(serde_json::from_slice(&fs::read(
                self.jobs.path(&self.job, "json")?,
            )?)?)
        }
    }

    #[cfg(unix)]
    const APPEND: &str = "echo formatted >> a.txt; echo formatted >> b.txt; echo new > made.txt";

    #[cfg(unix)]
    #[test]
    fn format_edits_of_the_jobs_files_land_and_other_files_are_restored() -> Result<()> {
        let fx = FormatFixture::new(&format!("format = ['{APPEND}', 'echo second >> a.txt']"))?;
        let head = fx.format_and_seal()?;
        assert_eq!(fx.read("a.txt")?, "job\nformatted\nsecond\n");
        assert_eq!(fx.read("b.txt")?, "seed\n");
        assert!(!fx.worktree.path.join("made.txt").exists());
        assert_eq!(fx.worktree.sealed_paths(&head)?, [PathBuf::from("a.txt")]);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn a_failing_format_command_keeps_the_work_and_warns() -> Result<()> {
        let fx = FormatFixture::new(&format!("format = '{APPEND}; echo boom >&2; exit 1'"))?;
        let head = fx.format_and_seal()?;
        assert_eq!(fx.read("a.txt")?, "job\n");
        assert_eq!(fx.read("b.txt")?, "seed\n");
        assert!(!fx.worktree.path.join("made.txt").exists());
        assert_eq!(fx.worktree.sealed_paths(&head)?, [PathBuf::from("a.txt")]);
        let record = fx.record()?;
        let warning = record["warnings"][0].as_str().context("warning")?;
        assert!(
            warning.contains("exit 1") && warning.ends_with(": boom"),
            "{warning}"
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn unset_format_runs_nothing() -> Result<()> {
        let fx = FormatFixture::new("")?;
        fx.format_and_seal()?;
        assert_eq!(fx.read("a.txt")?, "job\n");
        assert!(fx.record()?["warnings"][0].is_null());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn an_approved_commit_is_not_formatted() -> Result<()> {
        let fx = FormatFixture::new(&format!("format = '{APPEND}'"))?;
        let approved = fx.worktree.seal(&fx.job, &[])?;
        let mut record = fx.record()?;
        let at = Utc::now();
        record["reviews"] = json!([{
            "base": fx.worktree.review_base(),
            "commit": approved,
            "requested": at,
            "verdict": {"action": "approved", "reason": "ok", "at": at},
        }]);
        fs::write(fx.jobs.path(&fx.job, "json")?, serde_json::to_vec(&record)?)?;
        assert!(fx.jobs.review_approved_at(&fx.job).is_some());
        assert_eq!(fx.format_and_seal()?, approved);
        assert_eq!(fx.read("a.txt")?, "job\n");
        Ok(())
    }
}
