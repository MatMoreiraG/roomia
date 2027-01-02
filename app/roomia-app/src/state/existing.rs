//! Leaders already running for a room outside this window: found from core's records
//! (`roomia_core::leaders`), with two ways to take one over here. No GPUI types.
//!
//! **Resume here and end the other:** end the other leader (core checks it is the recorded
//! process before every signal), and resume its session here only once confirmed gone.
//! **Resume here as a branch:** the other keeps running; the session resumes as a copy.
//! Both need the program's support (`leaders::support`); where missing, the reason is shown
//! instead of the choice.

use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    time::Duration,
};

use roomia_core::leaders::{self, Activity, Liveness, Record, TakeOver};
pub use roomia_core::leaders::{Leftovers, Resume, check_leftovers, end_for_resume};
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

/// The stand-in leaders and the fake roomia are shell scripts.
#[cfg(all(test, unix))]
mod tests {
    use std::{
        ffi::OsString,
        fs,
        process::{Command, Stdio},
        thread,
        time::Instant,
    };

    use chrono::Utc;
    use roomia_core::leaders::{Grace, LeftoverProcess, ProcessDetails};
    use roomia_term::emulator::Answers;

    use super::*;
    use crate::state::leader::{Launch, find_roomia};

    /// Core's split with the app's process list.
    fn filter_leftovers_with_job_processes(
        own: u32,
        runners: &[u32],
        processes: &[roomia_term::reap::Process],
        job_processes: &[ProcessDetails],
        worktrees: &[PathBuf],
        leftovers: Vec<LeftoverProcess>,
    ) -> Leftovers {
        let parents: Vec<_> = processes.iter().map(|p| (p.pid, p.parent)).collect();
        leaders::filter_leftovers(own, runners, &parents, job_processes, worktrees, leftovers)
    }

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

    /// One split of leftovers by the app (pid 100). A `None` expectation is not checked.
    #[derive(Default)]
    struct Split {
        case: &'static str,
        runners: Vec<u32>,
        processes: Vec<roomia_term::reap::Process>,
        details: Vec<ProcessDetails>,
        worktrees: Vec<PathBuf>,
        leftovers: Vec<LeftoverProcess>,
        remaining: Option<Vec<LeftoverProcess>>,
        jobs: Option<Vec<LeftoverProcess>>,
        replaced: Option<Vec<LeftoverProcess>>,
        resume: Option<Resume>,
    }

    #[test]
    fn filter_leftovers_drops_the_app_and_everything_under_it() {
        let app_alone = || vec![fake_process(100, 1)];

        // A job runner (400) with the merge gate's test processes under it, plus an unrelated
        // process (200) the old leader started.
        let gate = vec![
            leftover(400, "roomia"),
            leftover(401, "cargo"),
            leftover(402, "rustc"),
            leftover(403, "bwrap"),
            leftover(404, "opencode"),
        ];

        let without_runner = vec![leftover(401, "cargo"), leftover(402, "rustc")];

        let directory = PathBuf::from("/home/user/.local/state/roomia/worktrees");
        let checkout = directory.join("room-a1b2c/checkout");
        let integration = directory.join("workspace-key.integration/checkout");
        let worktrees = vec![checkout.clone(), integration.clone()];
        let worktree_processes = || {
            vec![
                fake_process(100, 1),
                fake_process(400, 1),   // an agent in this job's checkout
                fake_process(401, 400), // a subprocess that changed its working folder
                fake_process(600, 1),   // the merge gate in the integration checkout
                fake_process(601, 600), // cargo
                fake_process(500, 1),   // an unrelated process in a neighboring checkout
            ]
        };
        let worktree_details = || {
            vec![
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
            ]
        };
        let in_worktrees = vec![
            leftover(400, "opencode"),
            leftover(401, "rustc"),
            leftover(600, "bwrap"),
            leftover(601, "cargo"),
        ];

        let still_writing = vec![
            leftover(300, "roomia (deleted)"),
            leftover(301, "roomia (deleted)"),
            leftover(302, "claude (deleted)"),
        ];

        for split in [
            Split {
                case: "the app and everything under it is dropped",
                processes: vec![
                    fake_process(100, 1),   // the app
                    fake_process(101, 100), // a terminal it started
                    fake_process(102, 101), // the leader's CLI
                    fake_process(103, 102), // the new session's MCP server
                    fake_process(200, 1),   // the old leader's process
                ],
                leftovers: vec![
                    leftover(100, "roomia-app"),
                    leftover(101, "sh"),
                    leftover(103, "roomia"),
                    leftover(200, "sleep"),
                ],
                remaining: Some(vec![leftover(200, "sleep")]),
                jobs: Some(Vec::new()),
                replaced: Some(Vec::new()),
                ..Split::default()
            },
            Split {
                case: "what is not the old leader's is skipped",
                processes: app_alone(),
                details: vec![job_process(500, &["/usr/bin/roomia", "mcp"], None)],
                leftovers: vec![
                    leftover(900, "roomia-app"),
                    leftover(500, "roomia"),
                    leftover(501, "cargo"),
                    leftover(502, "rustc"),
                    leftover(503, "roomia (deleted)"),
                    leftover(200, "sleep"),
                ],
                remaining: Some(vec![leftover(200, "sleep")]),
                replaced: Some(vec![leftover(503, "roomia (deleted)")]),
                ..Split::default()
            },
            Split {
                case: "room and account names are not subcommands",
                processes: app_alone(),
                details: vec![
                    job_process(500, &["roomia", "--room", "mcp", "lead", "work"], None),
                    job_process(501, &["roomia", "--room=/r", "lead", "job-run"], None),
                    job_process(502, &["roomia", "--room", "lead", "status"], None),
                    job_process(503, &["roomia", "--room=/r", "mcp"], None),
                ],
                leftovers: vec![
                    leftover(500, "roomia (deleted)"),
                    leftover(501, "roomia"),
                    leftover(502, "roomia (deleted)"),
                    leftover(503, "roomia"),
                ],
                remaining: Some(vec![
                    leftover(500, "roomia (deleted)"),
                    leftover(501, "roomia"),
                ]),
                jobs: Some(Vec::new()),
                replaced: Some(vec![leftover(502, "roomia (deleted)")]),
                ..Split::default()
            },
            Split {
                case: "a build tool alone is ready",
                processes: app_alone(),
                leftovers: vec![leftover(501, "cargo")],
                resume: Some(Resume::Ready),
                ..Split::default()
            },
            Split {
                case: "a binary replaced by an install is set apart",
                processes: app_alone(),
                leftovers: vec![leftover(300, "roomia (deleted)"), leftover(301, "claude")],
                remaining: Some(vec![leftover(301, "claude")]),
                replaced: Some(vec![leftover(300, "roomia (deleted)")]),
                ..Split::default()
            },
            Split {
                case: "a replaced binary that can still write blocks",
                processes: app_alone(),
                details: vec![
                    job_process(
                        300,
                        &["/usr/bin/roomia", "--room", "/r", "call", "codex"],
                        None,
                    ),
                    job_process(301, &["/usr/bin/roomia", "worker"], None),
                ],
                leftovers: still_writing.clone(),
                remaining: Some(still_writing),
                replaced: Some(Vec::new()),
                ..Split::default()
            },
            Split {
                case: "a replaced binary alone does not block",
                processes: app_alone(),
                leftovers: vec![leftover(300, "roomia (deleted)")],
                remaining: Some(Vec::new()),
                replaced: Some(vec![leftover(300, "roomia (deleted)")]),
                resume: Some(Resume::Ready),
                ..Split::default()
            },
            Split {
                case: "a job runner and its descendants are grouped",
                runners: vec![400],
                processes: vec![
                    fake_process(100, 1),   // the app
                    fake_process(400, 1),   // the job runner (`roomia job-run`)
                    fake_process(401, 400), // cargo
                    fake_process(402, 401), // rustc
                    fake_process(403, 400), // bwrap
                    fake_process(404, 403), // opencode
                    fake_process(200, 1),   // the old leader's process
                ],
                leftovers: [gate.clone(), vec![leftover(200, "sleep")]].concat(),
                remaining: Some(vec![leftover(200, "sleep")]),
                jobs: Some(gate),
                replaced: Some(Vec::new()),
                ..Split::default()
            },
            Split {
                case: "a job runner's tree alone does not block",
                runners: vec![400],
                processes: vec![
                    fake_process(100, 1),
                    fake_process(400, 1),
                    fake_process(401, 400),
                ],
                leftovers: vec![leftover(400, "roomia"), leftover(401, "cargo")],
                remaining: Some(Vec::new()),
                jobs: Some(vec![leftover(400, "roomia"), leftover(401, "cargo")]),
                resume: Some(Resume::Ready),
                ..Split::default()
            },
            Split {
                case: "a `roomia job-run` without a recorded runner is grouped",
                processes: vec![
                    fake_process(100, 1),
                    fake_process(400, 1),   // a `roomia job-run` process
                    fake_process(401, 400), // cargo
                    fake_process(402, 401), // rustc
                    fake_process(200, 1),   // the old leader's process
                ],
                details: vec![job_process(
                    400,
                    &["/usr/bin/roomia", "--room", "/room", "job-run", "a1b2c"],
                    None,
                )],
                leftovers: [without_runner.clone(), vec![leftover(200, "sleep")]].concat(),
                remaining: Some(vec![leftover(200, "sleep")]),
                jobs: Some(without_runner.clone()),
                resume: Some(Resume::AskAbout(Leftovers {
                    remaining: vec![leftover(200, "sleep")],
                    jobs: without_runner,
                    replaced: Vec::new(),
                })),
                ..Split::default()
            },
            Split {
                case: "worktree processes are grouped and unrelated ones kept",
                processes: worktree_processes(),
                details: worktree_details(),
                worktrees: worktrees.clone(),
                leftovers: [in_worktrees.clone(), vec![leftover(500, "make")]].concat(),
                remaining: Some(vec![leftover(500, "make")]),
                jobs: Some(in_worktrees.clone()),
                ..Split::default()
            },
            Split {
                case: "worktree processes alone do not block",
                processes: worktree_processes(),
                details: worktree_details(),
                worktrees,
                leftovers: in_worktrees,
                resume: Some(Resume::Ready),
                ..Split::default()
            },
            // A process is a job's only while it is under the runner; an unrelated process, or
            // one under a runner that is not a live job, still needs a decision.
            Split {
                case: "a process outside every live runner remains",
                runners: vec![400],
                processes: vec![
                    fake_process(100, 1),
                    fake_process(400, 1),   // a live job runner
                    fake_process(401, 400), // its child
                    fake_process(500, 1),   // a runner of a finished job, not passed in
                    fake_process(501, 500),
                ],
                leftovers: vec![
                    leftover(401, "cargo"),
                    leftover(500, "roomia"),
                    leftover(501, "make"),
                ],
                remaining: Some(vec![leftover(500, "roomia"), leftover(501, "make")]),
                jobs: Some(vec![leftover(401, "cargo")]),
                ..Split::default()
            },
            // A process under the app is dropped even when its pid is also named as a job
            // runner.
            Split {
                case: "own processes win over job grouping",
                runners: vec![400],
                processes: vec![
                    fake_process(100, 1),
                    fake_process(400, 100),
                    fake_process(401, 400),
                ],
                leftovers: vec![leftover(401, "cargo")],
                remaining: Some(Vec::new()),
                jobs: Some(Vec::new()),
                replaced: Some(Vec::new()),
                ..Split::default()
            },
            Split {
                case: "a replaced roomia mcp server is skipped",
                processes: app_alone(),
                details: vec![job_process(300, &["/usr/bin/roomia", "mcp"], None)],
                leftovers: vec![leftover(300, "roomia (deleted)"), leftover(200, "sleep")],
                remaining: Some(vec![leftover(200, "sleep")]),
                jobs: Some(Vec::new()),
                replaced: Some(Vec::new()),
                ..Split::default()
            },
        ] {
            let case = split.case;
            let got = filter_leftovers_with_job_processes(
                100,
                &split.runners,
                &split.processes,
                &split.details,
                &split.worktrees,
                split.leftovers,
            );
            if let Some(remaining) = split.remaining {
                assert_eq!(got.remaining, remaining, "{case}");
            }
            if let Some(jobs) = split.jobs {
                assert_eq!(got.jobs, jobs, "{case}");
            }
            if let Some(replaced) = split.replaced {
                assert_eq!(got.replaced, replaced, "{case}");
            }
            if let Some(resume) = split.resume {
                assert_eq!(got.into_resume(), resume, "{case}");
            }
        }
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

        assert_resumes_here(dir.path(), &records, &other);
    }

    fn assert_resumes_here(dir: &Path, records: &Path, other: &ExistingLeader) {
        let room = &other.record.room;
        let workspace = &other.record.workspace;
        let launch = Launch {
            roomia: fake_roomia(dir),
            room: room.to_owned(),
            workspace: other.folder(workspace),
            account: other.record.account.clone(),
            args: lead_args(&other.resume, false).unwrap(),
        };
        let (mut session, _updates, _status) = launch.spawn(Answers::default(), records).unwrap();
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
        let records = dir.path().join("leaders");
        leaders::write(&records, &rec).unwrap();
        let other = read(
            &records,
            dir.path(),
            &BTreeSet::new(),
            &RoomPaths::default(),
        )
        .remove(0);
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
        // Continue anyway takes the same launch path while the old child is still listed.
        assert_resumes_here(dir.path(), &records, &other);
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
