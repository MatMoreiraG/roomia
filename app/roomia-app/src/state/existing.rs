//! Leaders that already run for a room outside this window: found from core's records
//! (`roomia_core::leaders`), and the two ways to take one over here. No GPUI types.
//!
//! - **Resume here and end the other.** End the other leader (core checks it is the recorded
//!   process before every signal), and resume its session here only once it is confirmed gone.
//! - **Resume here as a branch.** The other keeps running; the session is resumed as a copy.
//!
//! Each needs the program's support (`leaders::support`); where it is missing, the reason is
//! shown instead of the choice.

use std::{
    collections::BTreeSet,
    ffi::OsString,
    path::{Path, PathBuf},
    time::Duration,
};

use roomia_core::leaders::{
    self, Activity, Ended, Grace, LeftoverProcess, Liveness, Record, TakeOver,
};
use roomia_core::registry::RoomPaths;

/// A leader of the room that runs outside this window.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExistingLeader {
    pub record: Record,
    /// `Err` with the reason when core could not check that the process is the recorded leader;
    /// such a leader is never ended from the app.
    pub verified: Result<(), String>,
    /// Resuming its session here after ending it.
    pub resume: TakeOver,
    /// Resuming its session here as a branch while it keeps running.
    pub fork: TakeOver,
}

impl ExistingLeader {
    fn of(found: leaders::Found) -> Self {
        let verified = match found.liveness {
            Liveness::Running => Ok(()),
            Liveness::Unverified(why) => Err(why),
            Liveness::Gone => Err("it is gone".into()),
        };
        Self {
            resume: leaders::resume_choice(&found.record),
            fork: leaders::fork_choice(&found.record),
            record: found.record,
            verified,
        }
    }

    /// Why "resume here and end the other" is not offered, or `None` when it is.
    pub fn resume_blocked(&self) -> Option<String> {
        if let TakeOver::No(why) = &self.resume {
            return Some(why.clone());
        }
        self.verified.as_ref().err().map(|why| {
            format!("the app cannot check that process {} is this leader ({why}), so it will not end it", self.record.pid)
        })
    }

    /// Why "resume here as a branch" is not offered, or `None` when it is.
    pub fn fork_blocked(&self) -> Option<String> {
        match &self.fork {
            TakeOver::No(why) => Some(why.clone()),
            _ => None,
        }
    }

    /// The folder to resume in: the one the other leader runs in, since Claude Code and Codex
    /// look for sessions by folder; else `fallback` (the room's project folder).
    pub fn folder(&self, fallback: &Path) -> PathBuf {
        if self.record.workspace.is_dir() {
            self.record.workspace.clone()
        } else {
            fallback.to_owned()
        }
    }
}

/// The running leaders of `room` recorded in `dir`, leaving out the processes in `own` (the
/// leaders this window started and everything under them). Reads only.
pub fn read(
    dir: &Path,
    room: &Path,
    own: &BTreeSet<u32>,
    paths: &RoomPaths,
) -> Vec<ExistingLeader> {
    running(dir, room, paths)
        .into_iter()
        .filter(|found| !own.contains(&found.record.pid) && !own.contains(&found.record.wrapper))
        .map(ExistingLeader::of)
        .collect()
}

pub fn running(dir: &Path, room: &Path, paths: &RoomPaths) -> Vec<leaders::Found> {
    let room = room.canonicalize().unwrap_or_else(|_| room.to_owned());
    leaders::running_located(dir, paths)
        .remove(&room)
        .unwrap_or_default()
}

/// Every process in the sessions of this window's leader terminals (`leaders` are their shells).
pub fn own_processes(leaders: &[u32]) -> BTreeSet<u32> {
    if leaders.is_empty() {
        return BTreeSet::new();
    }
    roomia_term::reap::members(&roomia_term::reap::processes(), leaders)
}

/// The `roomia lead` arguments after the account for a take-over: `--resume [ID]`, and `--fork`
/// for a branch. `None` when the program cannot do it.
pub fn lead_args(take: &TakeOver, fork: bool) -> Option<Vec<String>> {
    let mut args = match take {
        TakeOver::ById(id) => vec!["--resume".to_owned(), id.clone()],
        TakeOver::Picker => vec!["--resume".to_owned()],
        TakeOver::No(_) => return None,
    };
    if fork {
        args.push("--fork".into());
    }
    Some(args)
}

/// Whether the other leader looks in the middle of a reply (see `leaders::activity`).
/// `sample` is `poll.activity_ms`.
pub fn activity(record: &Record, sample: Duration) -> Activity {
    leaders::activity(record, sample)
}

/// The processes still worth showing after the other leader exited, apart from the ones that are
/// not its leftovers at all.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Leftovers {
    /// The old leader's processes that still run; these need a decision.
    pub remaining: Vec<LeftoverProcess>,
    /// The runner of a job of this room and what it started (the merge gate, a called agent);
    /// grouped apart, never blocking, since the job keeps its own lifecycle.
    pub jobs: Vec<LeftoverProcess>,
    /// Older roomia processes whose binary an install replaced (`... (deleted)`); mentioned in one
    /// short line, never blocking.
    pub replaced: Vec<LeftoverProcess>,
}

impl Leftovers {
    /// `Ready` once nothing remains that needs a decision: jobs of this room and replaced
    /// binaries are shown but never block.
    fn into_resume(self) -> Resume {
        if self.remaining.is_empty() {
            Resume::Ready
        } else {
            Resume::AskAbout(self)
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Resume {
    Ready,
    AskAbout(Leftovers),
}

/// End the other leader. Ask before resuming if any remaining processes need attention.
pub fn end_for_resume(record: &Record, grace: Grace) -> Result<Resume, String> {
    match leaders::end(record, grace) {
        Ok(Ended::Gone { .. }) => Ok(Resume::Ready),
        Ok(Ended::LeftOver { processes, .. }) => Ok(resolve(&record.room, processes)),
        Err(error) => Err(format!(
            "could not end the other leader: {error:#}. Nothing was resumed."
        )),
    }
}

/// Retry after the leader's exit was confirmed. Only check the remaining processes.
pub fn check_leftovers(record: &Record, wait: Duration) -> Resume {
    let runners = roomia_core::jobs::running_runners(&record.room);
    let processes = roomia_term::reap::processes();
    let job_processes = process_details(&processes);
    let worktrees = job_worktree_dirs(&record.room);
    let leftovers =
        leaders::wait_for_leftovers_filtered(&record.run, record.pid, wait, |leftovers| {
            let processes = roomia_term::reap::processes();
            !filter_leftovers_with_job_processes(
                std::process::id(),
                &runners,
                &processes,
                &job_processes,
                &worktrees,
                leftovers.to_vec(),
            )
            .remaining
            .is_empty()
        });
    resolve(&record.room, leftovers)
}

/// Split what `wait_for_leftovers` found from the processes that are not the old leader's. The
/// runners of this room's live jobs are read here, so the pure split below can be tested with
/// made-up process trees.
fn resolve(room: &Path, leftovers: Vec<LeftoverProcess>) -> Resume {
    let processes = roomia_term::reap::processes();
    let runners = roomia_core::jobs::running_runners(room);
    let job_processes = process_details(&processes);
    let worktrees = job_worktree_dirs(room);
    filter_leftovers_with_job_processes(
        std::process::id(),
        &runners,
        &processes,
        &job_processes,
        &worktrees,
        leftovers,
    )
    .into_resume()
}

/// Split leftovers using the app's process tree and the known live job runner pids.
#[cfg(all(test, unix))]
fn filter_leftovers(
    own: u32,
    runners: &[u32],
    processes: &[roomia_term::reap::Process],
    leftovers: Vec<LeftoverProcess>,
) -> Leftovers {
    filter_leftovers_with_job_processes(own, runners, processes, &[], &[], leftovers)
}

/// Split what remains apart from the app's own processes, this room's jobs and replaced binaries.
/// Pure: all process data and the worktrees directory are passed in.
///
/// The app's process tree inherited the run id but is not the old leader's, so it is dropped. A
/// process under a running or merging job runner, a `roomia job-run` process or a job worktree is
/// kept apart: the job owns it and keeps running. Replaced binaries are kept apart too. Neither
/// group blocks the resume.
fn filter_leftovers_with_job_processes(
    own: u32,
    runners: &[u32],
    processes: &[roomia_term::reap::Process],
    job_processes: &[ProcessDetails],
    worktrees: &[PathBuf],
    leftovers: Vec<LeftoverProcess>,
) -> Leftovers {
    let own_tree = tree(processes, [own]);
    let job_roots = runners
        .iter()
        .copied()
        .chain(job_processes.iter().filter_map(|process| {
            (is_job_runner(&process.command_line)
                || process
                    .cwd
                    .as_deref()
                    .is_some_and(|cwd| worktrees.iter().any(|worktree| cwd.starts_with(worktree))))
            .then_some(process.pid)
        }));
    let job_tree = tree(processes, job_roots);
    let mut split = Leftovers::default();
    for leftover in leftovers {
        let command_line = job_processes
            .iter()
            .find(|process| process.pid == leftover.pid)
            .map(|process| process.command_line.as_slice())
            .unwrap_or_default();
        if own_tree.contains(&leftover.pid) {
            continue;
        }
        if job_tree.contains(&leftover.pid) {
            split.jobs.push(leftover);
        } else if is_never_leftover(&leftover.name, command_line) {
            continue;
        } else if is_idle_replaced_roomia(&leftover.name, command_line) {
            split.replaced.push(leftover);
        } else {
            split.remaining.push(leftover);
        }
    }
    split
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct ProcessDetails {
    pid: u32,
    command_line: Vec<OsString>,
    cwd: Option<PathBuf>,
}

#[cfg(target_os = "linux")]
fn process_details(processes: &[roomia_term::reap::Process]) -> Vec<ProcessDetails> {
    processes
        .iter()
        .map(|process| ProcessDetails {
            pid: process.pid,
            command_line: roomia_platform::process::command_line(process.pid).unwrap_or_default(),
            cwd: std::fs::read_link(format!("/proc/{}/cwd", process.pid)).ok(),
        })
        .collect()
}

/// macOS gives command lines but no working folders.
#[cfg(target_os = "macos")]
fn process_details(processes: &[roomia_term::reap::Process]) -> Vec<ProcessDetails> {
    processes
        .iter()
        .map(|process| ProcessDetails {
            pid: process.pid,
            command_line: roomia_platform::process::command_line(process.pid).unwrap_or_default(),
            cwd: None,
        })
        .collect()
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn process_details(_processes: &[roomia_term::reap::Process]) -> Vec<ProcessDetails> {
    Vec::new()
}

fn job_worktree_dirs(room: &Path) -> Vec<PathBuf> {
    // If state paths cannot be read, leave these processes in `remaining` rather than exempting
    // them from the user's decision.
    roomia_core::room::Room::open(room)
        .and_then(|room| roomia_core::workspace::process_worktree_dirs(&room))
        .unwrap_or_default()
}

/// Processes that are never the old leader's leftovers: the app itself, a roomia MCP server, and
/// cargo or rustc builds started from the old session. A replaced binary (`... (deleted)`) is
/// recognised by the same names.
fn is_never_leftover(name: &str, command_line: &[OsString]) -> bool {
    let name = name.strip_suffix(" (deleted)").unwrap_or(name);
    let is_roomia = command_line
        .first()
        .and_then(|program| Path::new(program).file_name())
        .is_some_and(|program| program.to_string_lossy().starts_with("roomia"));
    matches!(name, "roomia-app" | "cargo" | "rustc")
        || (is_roomia
            && command_line
                .iter()
                .skip(1)
                .any(|argument| argument == "mcp"))
}

/// A roomia whose binary an install replaced and that runs no agent. A replaced `call`, `worker`
/// or `lead` can still write to the room, and so can any other replaced program.
fn is_idle_replaced_roomia(name: &str, command_line: &[OsString]) -> bool {
    name == "roomia (deleted)"
        && !command_line
            .iter()
            .skip(1)
            .any(|argument| argument == "call" || argument == "worker" || argument == "lead")
}

fn is_job_runner(command_line: &[OsString]) -> bool {
    let is_roomia = command_line
        .first()
        .and_then(|program| Path::new(program).file_name())
        .is_some_and(|name| name == "roomia");
    is_roomia && command_line.iter().any(|argument| argument == "job-run")
}

/// `roots` and every descendant of them in `processes`.
fn tree(
    processes: &[roomia_term::reap::Process],
    roots: impl IntoIterator<Item = u32>,
) -> BTreeSet<u32> {
    let mut found: BTreeSet<u32> = roots.into_iter().collect();
    loop {
        let before = found.len();
        let children: Vec<u32> = processes
            .iter()
            .filter(|process| found.contains(&process.parent))
            .map(|process| process.pid)
            .collect();
        found.extend(children);
        if found.len() == before {
            break;
        }
    }
    found
}

/// The stand-in leaders and the fake roomia are shell scripts.
#[cfg(all(test, unix))]
mod tests {
    use std::{
        fs,
        process::{Command, Stdio},
        thread,
        time::Instant,
    };

    use chrono::Utc;
    use roomia_term::emulator::Answers;

    use super::*;
    use crate::state::leader::{Launch, find_roomia};

    fn wait_until(limit: Duration, mut done: impl FnMut() -> bool) -> bool {
        let start = Instant::now();
        while start.elapsed() < limit {
            if done() {
                return true;
            }
            thread::sleep(Duration::from_millis(20));
        }
        done()
    }

    /// A stand-in for another leader: a process this test starts, with a run id. `script` writes
    /// the file `READY` stands for before it execs `sleep`.
    fn other_leader(run: &str, script: &str, ready: &Path) -> std::process::Child {
        let mut child = Command::new("/bin/sh")
            .args([
                "-c",
                &script.replace("READY", &format!("'{}'", ready.display())),
            ])
            .env(leaders::RUN_VAR, run)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        // Poll for the file instead of assuming the child is ready after a fixed time; a loaded
        // machine can delay the shell by many seconds.
        if !wait_until(Duration::from_secs(30), || ready.exists()) {
            let _ = child.kill();
            let _ = child.wait();
            panic!(
                "the stand-in leader (run {run}) did not create its READY file {} within 30 s",
                ready.display()
            );
        }

        // READY is written before exec. Wait for the new command line and environment to be readable.
        let pid = child.id();
        if !wait_until(Duration::from_secs(5), || {
            roomia_platform::process::command_line(pid).is_some_and(|args| {
                args.first().is_some_and(|program| {
                    std::path::Path::new(program).file_name() == Some("sleep".as_ref())
                })
            }) && roomia_platform::process::environment(pid).is_ok_and(|env| !env.is_empty())
        }) {
            let _ = child.kill();
            let _ = child.wait();
            panic!(
                "the stand-in leader (pid {pid}, run {run}) did not have a sleep command line and a non-empty environment within 5 s after READY"
            );
        }
        child
    }

    /// Kills and reaps the stand-in leader when the test ends, including when an assertion fails.
    struct Reaper(std::process::Child);

    impl Drop for Reaper {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn record(room: &Path, workspace: &Path, pid: u32, run: &str, program: &str) -> Record {
        Record {
            room: room.to_owned(),
            account: "work".into(),
            program: program.into(),
            pid,
            birth: leaders::birth(pid),
            wrapper: pid,
            run: run.into(),
            session: Some("0b0e5c6a-1111-4222-8333-444455556666".into()),
            transcript: None,
            workspace: workspace.to_owned(),
            started: Utc::now(),
            resumed: None,
            fork: false,
            picked: false,
            room_id: None,
        }
    }

    const FAKE_ROOMIA: &str = "#!/bin/sh\necho \"fake leader: $*\"\nexec sleep 30\n";

    fn fake_roomia(dir: &Path) -> PathBuf {
        let roomia = dir.join("bin/roomia");
        fs::create_dir_all(roomia.parent().unwrap()).unwrap();
        crate::state::write_test_script(&roomia, FAKE_ROOMIA);
        find_roomia(Some(&roomia)).unwrap()
    }

    #[test]
    fn lists_other_leaders_with_what_each_program_allows_and_skips_its_own() {
        let dir = tempfile::tempdir().unwrap();
        let room = dir.path().join("room");
        fs::create_dir_all(&room).unwrap();
        let records = dir.path().join("leaders");
        let run = leaders::new_run_id();
        let mut child = other_leader(&run, ": > READY; exec sleep 30", &dir.path().join("ready"));
        let mut rec = record(&room, dir.path(), child.id(), &run, "opencode");
        rec.session = None;
        leaders::write(&records, &rec).unwrap();

        let found = read(&records, &room, &BTreeSet::new(), &RoomPaths::default());
        assert_eq!(found.len(), 1);
        let other = &found[0];
        assert_eq!(other.verified, Ok(()));
        assert!(other.resume_blocked().unwrap().contains("does not report"));
        assert!(other.fork_blocked().unwrap().contains("no way to branch"));
        assert_eq!(other.folder(Path::new("/nowhere")), dir.path());

        // The same leader started in this window is not "another" one.
        assert!(
            read(
                &records,
                &room,
                &BTreeSet::from([child.id()]),
                &RoomPaths::default()
            )
            .is_empty()
        );
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(read(&records, &room, &BTreeSet::new(), &RoomPaths::default()).is_empty());
    }

    #[test]
    fn take_over_arguments() {
        let id = TakeOver::ById("s1".into());
        assert_eq!(lead_args(&id, false).unwrap(), ["--resume", "s1"]);
        assert_eq!(lead_args(&id, true).unwrap(), ["--resume", "s1", "--fork"]);
        assert_eq!(
            lead_args(&TakeOver::Picker, true).unwrap(),
            ["--resume", "--fork"]
        );
        assert_eq!(lead_args(&TakeOver::No("x".into()), false), None);
    }

    fn fake_process(pid: u32, parent: u32) -> roomia_term::reap::Process {
        roomia_term::reap::Process {
            pid,
            parent,
            session: pid,
            zombie: false,
        }
    }

    fn leftover(pid: u32, name: &str) -> LeftoverProcess {
        LeftoverProcess {
            pid,
            name: name.into(),
            reason: leaders::LeftoverReason::OldLeader,
        }
    }

    fn job_process(pid: u32, command_line: &[&str], cwd: Option<&Path>) -> ProcessDetails {
        ProcessDetails {
            pid,
            command_line: command_line
                .iter()
                .map(|argument| OsString::from(*argument))
                .collect(),
            cwd: cwd.map(Path::to_owned),
        }
    }

    #[test]
    fn filter_leftovers_drops_the_app_and_everything_under_it() {
        let processes = [
            fake_process(100, 1),   // the app
            fake_process(101, 100), // a terminal it started
            fake_process(102, 101), // the leader's CLI
            fake_process(103, 102), // the new session's MCP server
            fake_process(200, 1),   // the old leader's process
        ];
        let split = filter_leftovers(
            100,
            &[],
            &processes,
            vec![
                leftover(100, "roomia-app"),
                leftover(101, "sh"),
                leftover(103, "roomia"),
                leftover(200, "sleep"),
            ],
        );
        assert_eq!(split.remaining, vec![leftover(200, "sleep")]);
        assert!(split.jobs.is_empty());
        assert!(split.replaced.is_empty());
    }

    #[test]
    fn filter_leftovers_skips_what_is_not_the_old_leaders() {
        let processes = [fake_process(100, 1)];
        let details = [job_process(500, &["/usr/bin/roomia", "mcp"], None)];
        let split = filter_leftovers_with_job_processes(
            100,
            &[],
            &processes,
            &details,
            &[],
            vec![
                leftover(900, "roomia-app"),
                leftover(500, "roomia"),
                leftover(501, "cargo"),
                leftover(502, "rustc"),
                leftover(503, "roomia (deleted)"),
                leftover(200, "sleep"),
            ],
        );
        assert_eq!(split.remaining, vec![leftover(200, "sleep")]);
        assert_eq!(split.replaced, vec![leftover(503, "roomia (deleted)")]);
        let none = filter_leftovers(100, &[], &processes, vec![leftover(501, "cargo")]);
        assert_eq!(none.into_resume(), Resume::Ready);
    }

    #[test]
    fn filter_leftovers_separates_a_binary_replaced_by_an_install() {
        let processes = [fake_process(100, 1)];
        let split = filter_leftovers(
            100,
            &[],
            &processes,
            vec![leftover(300, "roomia (deleted)"), leftover(301, "claude")],
        );
        assert_eq!(split.remaining, vec![leftover(301, "claude")]);
        assert_eq!(split.replaced, vec![leftover(300, "roomia (deleted)")]);
    }

    #[test]
    fn a_replaced_binary_that_can_still_write_blocks() {
        let details = [
            job_process(
                300,
                &["/usr/bin/roomia", "--room", "/r", "call", "codex"],
                None,
            ),
            job_process(301, &["/usr/bin/roomia", "worker"], None),
        ];
        let leftovers = vec![
            leftover(300, "roomia (deleted)"),
            leftover(301, "roomia (deleted)"),
            leftover(302, "claude (deleted)"),
        ];
        let split = filter_leftovers_with_job_processes(
            100,
            &[],
            &[fake_process(100, 1)],
            &details,
            &[],
            leftovers.clone(),
        );
        assert_eq!(split.remaining, leftovers);
        assert!(split.replaced.is_empty());
    }

    #[test]
    fn a_replaced_binary_alone_does_not_block() {
        let split = filter_leftovers(
            100,
            &[],
            &[fake_process(100, 1)],
            vec![leftover(300, "roomia (deleted)")],
        );
        assert!(split.remaining.is_empty());
        assert_eq!(split.replaced, vec![leftover(300, "roomia (deleted)")]);
        assert_eq!(split.into_resume(), Resume::Ready);
    }

    #[test]
    fn filter_leftovers_groups_a_job_runner_and_its_descendants() {
        // A job runner (400) with the merge gate's test processes under it, plus an unrelated
        // process (200) the old leader started.
        let processes = [
            fake_process(100, 1),   // the app
            fake_process(400, 1),   // the job runner (`roomia job-run`)
            fake_process(401, 400), // cargo
            fake_process(402, 401), // rustc
            fake_process(403, 400), // bwrap
            fake_process(404, 403), // opencode
            fake_process(200, 1),   // the old leader's process
        ];
        let split = filter_leftovers(
            100,
            &[400],
            &processes,
            vec![
                leftover(400, "roomia"),
                leftover(401, "cargo"),
                leftover(402, "rustc"),
                leftover(403, "bwrap"),
                leftover(404, "opencode"),
                leftover(200, "sleep"),
            ],
        );
        assert_eq!(split.remaining, vec![leftover(200, "sleep")]);
        assert_eq!(
            split.jobs,
            vec![
                leftover(400, "roomia"),
                leftover(401, "cargo"),
                leftover(402, "rustc"),
                leftover(403, "bwrap"),
                leftover(404, "opencode"),
            ]
        );
        assert!(split.replaced.is_empty());
    }

    #[test]
    fn a_job_runner_tree_alone_does_not_block() {
        let processes = [
            fake_process(100, 1),
            fake_process(400, 1),
            fake_process(401, 400),
        ];
        let split = filter_leftovers(
            100,
            &[400],
            &processes,
            vec![leftover(400, "roomia"), leftover(401, "cargo")],
        );
        assert!(split.remaining.is_empty());
        assert_eq!(split.jobs.len(), 2);
        assert_eq!(split.into_resume(), Resume::Ready);
    }

    #[test]
    fn groups_a_roomia_job_run_and_its_descendants_without_a_recorded_runner() {
        let processes = [
            fake_process(100, 1),
            fake_process(400, 1),   // a `roomia job-run` process
            fake_process(401, 400), // cargo
            fake_process(402, 401), // rustc
            fake_process(200, 1),   // the old leader's process
        ];
        let job_processes = [job_process(
            400,
            &["/usr/bin/roomia", "--room", "/room", "job-run", "a1b2c"],
            None,
        )];
        let split = filter_leftovers_with_job_processes(
            100,
            &[],
            &processes,
            &job_processes,
            &[],
            vec![
                leftover(401, "cargo"),
                leftover(402, "rustc"),
                leftover(200, "sleep"),
            ],
        );
        assert_eq!(
            split.jobs,
            vec![leftover(401, "cargo"), leftover(402, "rustc")]
        );
        assert_eq!(split.remaining, vec![leftover(200, "sleep")]);
        assert_eq!(
            split.into_resume(),
            Resume::AskAbout(Leftovers {
                remaining: vec![leftover(200, "sleep")],
                jobs: vec![leftover(401, "cargo"), leftover(402, "rustc")],
                replaced: Vec::new(),
            })
        );
    }

    #[test]
    fn groups_worktree_processes_and_descendants_but_keeps_unrelated_processes() {
        let directory = PathBuf::from("/home/user/.local/state/roomia/worktrees");
        let checkout = directory.join("room-a1b2c/checkout");
        let integration = directory.join("workspace-key.integration/checkout");
        let processes = [
            fake_process(100, 1),
            fake_process(400, 1),   // an agent in this job's checkout
            fake_process(401, 400), // a subprocess that changed its working folder
            fake_process(600, 1),   // the merge gate in the integration checkout
            fake_process(601, 600), // cargo
            fake_process(500, 1),   // an unrelated process in a neighboring checkout
        ];
        let job_processes = [
            job_process(400, &["agent"], Some(&checkout.join("src"))),
            job_process(401, &["cargo"], None),
            job_process(600, &["sh"], Some(&integration)),
            job_process(601, &["cargo"], None),
            job_process(
                500,
                &["cargo"],
                Some(Path::new(
                    "/home/user/.local/state/roomia/worktrees-old/room-other/checkout",
                )),
            ),
        ];
        let split = filter_leftovers_with_job_processes(
            100,
            &[],
            &processes,
            &job_processes,
            &[checkout.clone(), integration.clone()],
            vec![
                leftover(400, "opencode"),
                leftover(401, "rustc"),
                leftover(600, "bwrap"),
                leftover(601, "cargo"),
                leftover(500, "make"),
            ],
        );
        assert_eq!(
            split.jobs,
            vec![
                leftover(400, "opencode"),
                leftover(401, "rustc"),
                leftover(600, "bwrap"),
                leftover(601, "cargo"),
            ]
        );
        assert_eq!(split.remaining, vec![leftover(500, "make")]);

        let jobs_only = filter_leftovers_with_job_processes(
            100,
            &[],
            &processes,
            &job_processes,
            &[checkout, integration],
            vec![
                leftover(400, "opencode"),
                leftover(401, "rustc"),
                leftover(600, "bwrap"),
                leftover(601, "cargo"),
            ],
        );
        assert_eq!(jobs_only.into_resume(), Resume::Ready);
    }

    /// A process is a job's only while it is under the runner; an unrelated process, or one
    /// under a runner that is not a live job, still needs a decision.
    #[test]
    fn a_process_outside_every_live_runner_still_remains() {
        let processes = [
            fake_process(100, 1),
            fake_process(400, 1),   // a live job runner
            fake_process(401, 400), // its child
            fake_process(500, 1),   // a runner of a finished job, not passed in
            fake_process(501, 500),
        ];
        let split = filter_leftovers(
            100,
            &[400],
            &processes,
            vec![
                leftover(401, "cargo"),
                leftover(500, "roomia"),
                leftover(501, "make"),
            ],
        );
        assert_eq!(
            split.remaining,
            vec![leftover(500, "roomia"), leftover(501, "make")]
        );
        assert_eq!(split.jobs, vec![leftover(401, "cargo")]);
    }

    /// A process under the app is dropped even when its pid is also named as a job runner.
    #[test]
    fn own_processes_win_over_job_grouping() {
        let processes = [
            fake_process(100, 1),
            fake_process(400, 100),
            fake_process(401, 400),
        ];
        let split = filter_leftovers(100, &[400], &processes, vec![leftover(401, "cargo")]);
        assert_eq!(split, Leftovers::default());
    }

    /// The whole "resume here and end the other" path with stand-ins: the other leader (started
    /// by this test) is ended and confirmed gone, then the fake `roomia` is started here with
    /// `lead work --resume ID` in the other leader's folder.
    #[test]
    #[cfg_attr(
        not(target_os = "linux"),
        ignore = "ending another leader needs Linux for now (core's leaders.rs)"
    )]
    fn ends_the_other_leader_then_resumes_its_session_here() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("project");
        fs::create_dir_all(&workspace).unwrap();
        let workspace = workspace.canonicalize().unwrap();
        let room = workspace.join(".roomia");
        let run = leaders::new_run_id();
        let mut child = other_leader(&run, ": > READY; exec sleep 30", &dir.path().join("ready"));
        let rec = record(&room, &workspace, child.id(), &run, "claude");
        let records = dir.path().join("leaders");
        leaders::write(&records, &rec).unwrap();
        let other = read(&records, &room, &BTreeSet::new(), &RoomPaths::default()).remove(0);
        assert_eq!(other.resume_blocked(), None);
        assert!(matches!(
            activity(&other.record, Duration::from_millis(800)),
            Activity::Idle(_)
        ));

        let reaper = thread::spawn(move || child.wait());
        let ended = end_for_resume(&other.record, Grace::default()).unwrap();
        reaper.join().unwrap().unwrap();
        assert_eq!(ended, Resume::Ready);

        let launch = Launch {
            roomia: fake_roomia(dir.path()),
            room: room.clone(),
            workspace: other.folder(&workspace),
            account: other.record.account.clone(),
            args: lead_args(&other.resume, false).unwrap(),
        };
        let (mut session, _updates, _status) = launch.spawn(Answers::default(), &records).unwrap();
        let expected = format!(
            "fake leader: --room {} lead work --resume 0b0e5c6a-1111-4222-8333-444455556666",
            room.display()
        );
        assert!(
            wait_until(Duration::from_secs(10), || session
                .screen_text()
                .replace('\n', "")
                .contains(&expected)),
            "{}",
            session.screen_text()
        );
        let pid = session.pid().unwrap();
        assert!(crate::state::leader::end_all(&[pid], Duration::from_millis(1500)).is_empty());
        let _ = session.exit_status();
    }

    #[test]
    #[cfg_attr(
        not(target_os = "linux"),
        ignore = "ending another leader needs Linux for now (core's leaders.rs)"
    )]
    fn remaining_processes_require_confirmation() {
        let dir = tempfile::tempdir().unwrap();
        let run = leaders::new_run_id();
        let mut child = other_leader(
            &run,
            "sleep 3 & : > READY; exec sleep 30",
            &dir.path().join("ready"),
        );
        let rec = record(dir.path(), dir.path(), child.id(), &run, "claude");
        let reaper = thread::spawn(move || child.wait());
        let grace = Grace {
            hangup: Duration::from_secs(2),
            term: Duration::from_secs(2),
            kill: Duration::from_secs(1),
            children: Duration::from_millis(200),
        };
        let ended = end_for_resume(&rec, grace).unwrap();
        reaper.join().unwrap().unwrap();
        let Resume::AskAbout(leftovers) = ended else {
            panic!("expected a remaining process, got {ended:?}");
        };
        assert_eq!(leftovers.remaining.len(), 1);
        assert_eq!(leftovers.remaining[0].name, "sleep");
        assert_ne!(leftovers.remaining[0].pid, rec.pid);
        assert_eq!(leaders::liveness(&rec), Liveness::Gone);
        assert_eq!(
            check_leftovers(&rec, Duration::ZERO),
            Resume::AskAbout(leftovers)
        );
        assert_eq!(check_leftovers(&rec, Duration::from_secs(5)), Resume::Ready);
    }

    #[test]
    #[cfg_attr(
        not(target_os = "linux"),
        ignore = "ending another leader needs Linux for now (core's leaders.rs)"
    )]
    fn an_unverified_leader_blocks_resume() {
        let dir = tempfile::tempdir().unwrap();
        let run = leaders::new_run_id();
        let mut child = Reaper(other_leader(
            &run,
            ": > READY; exec sleep 30",
            &dir.path().join("ready2"),
        ));
        let unverified = Record {
            birth: None,
            ..record(dir.path(), dir.path(), child.0.id(), &run, "claude")
        };
        let error = end_for_resume(&unverified, Grace::default()).unwrap_err();
        assert!(
            error.contains("not signalled") || error.contains("not verified"),
            "{error}"
        );
        assert!(child.0.try_wait().unwrap().is_none(), "it was signalled");
    }
}
