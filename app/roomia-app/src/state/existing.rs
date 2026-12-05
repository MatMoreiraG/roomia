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
    path::{Path, PathBuf},
    time::Duration,
};

use roomia_core::leaders::{self, Activity, Ended, Grace, Liveness, Record, TakeOver};

/// How long the activity check watches the other leader before asking.
pub const ACTIVITY_SAMPLE: Duration = Duration::from_millis(800);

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
pub fn read(dir: &Path, room: &Path, own: &BTreeSet<u32>) -> Vec<ExistingLeader> {
    leaders::running_for(dir, room)
        .into_iter()
        .filter(|found| !own.contains(&found.record.pid) && !own.contains(&found.record.wrapper))
        .map(ExistingLeader::of)
        .collect()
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
pub fn activity(record: &Record) -> Activity {
    leaders::activity(record, ACTIVITY_SAMPLE)
}

/// End the other leader for "resume here and end the other". `Ok` only when it and everything
/// carrying its run id are confirmed gone; otherwise the reason, and nothing may be resumed.
pub fn end_for_resume(record: &Record, grace: Grace) -> Result<String, String> {
    match leaders::end(record, grace) {
        Ok(Ended::Gone { signals }) if signals.is_empty() => {
            Ok("the other leader had already exited".to_owned())
        }
        Ok(Ended::Gone { signals }) => Ok(format!(
            "the other leader ended after {}",
            signals.join(", ")
        )),
        Ok(Ended::LeftOver { pids, .. }) => Err(format!(
            "the other leader exited, but processes it started still run ({}); nothing was \
             resumed. Try again once they are gone.",
            pids.iter()
                .map(u32::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        )),
        Err(error) => Err(format!(
            "could not end the other leader: {error:#}. Nothing was resumed."
        )),
    }
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        os::unix::fs::PermissionsExt,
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
    /// the file `READY` stands for once it is set up.
    fn other_leader(run: &str, script: &str, ready: &Path) -> std::process::Child {
        let child = Command::new("/bin/sh")
            .args([
                "-c",
                &script.replace("READY", &format!("'{}'", ready.display())),
            ])
            .env(leaders::RUN_VAR, run)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        assert!(wait_until(Duration::from_secs(5), || ready.exists()));
        child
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
        }
    }

    const FAKE_ROOMIA: &str = "#!/bin/sh\necho \"fake leader: $*\"\nexec sleep 30\n";

    fn fake_roomia(dir: &Path) -> PathBuf {
        let roomia = dir.join("bin/roomia");
        fs::create_dir_all(roomia.parent().unwrap()).unwrap();
        fs::write(&roomia, FAKE_ROOMIA).unwrap();
        fs::set_permissions(&roomia, fs::Permissions::from_mode(0o755)).unwrap();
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

        let found = read(&records, &room, &BTreeSet::new());
        assert_eq!(found.len(), 1);
        let other = &found[0];
        assert_eq!(other.verified, Ok(()));
        assert!(other.resume_blocked().unwrap().contains("does not report"));
        assert!(other.fork_blocked().unwrap().contains("no way to branch"));
        assert_eq!(other.folder(Path::new("/nowhere")), dir.path());

        // The same leader started in this window is not "another" one.
        assert!(read(&records, &room, &BTreeSet::from([child.id()])).is_empty());
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(read(&records, &room, &BTreeSet::new()).is_empty());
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

    /// The whole "resume here and end the other" path with stand-ins: the other leader (started
    /// by this test) is ended and confirmed gone, then the fake `roomia` is started here with
    /// `lead work --resume ID` in the other leader's folder.
    #[test]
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
        let other = read(&records, &room, &BTreeSet::new()).remove(0);
        assert_eq!(other.resume_blocked(), None);
        assert!(matches!(activity(&other.record), Activity::Idle(_)));

        let reaper = thread::spawn(move || child.wait());
        let ended = end_for_resume(&other.record, Grace::default()).unwrap();
        reaper.join().unwrap().unwrap();
        assert!(ended.contains("SIGHUP"), "{ended}");

        let launch = Launch {
            roomia: fake_roomia(dir.path()),
            room: room.clone(),
            workspace: other.folder(&workspace),
            account: other.record.account.clone(),
            args: lead_args(&other.resume, false).unwrap(),
        };
        let (mut session, _updates) = launch.spawn(Answers::default()).unwrap();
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
        assert!(crate::state::leader::end_all(&[pid]).is_empty());
        let _ = session.exit_status();
    }

    /// When the other leader cannot be confirmed gone, nothing is resumed: here a helper it
    /// started keeps its run id past the wait.
    #[test]
    fn a_leader_not_confirmed_gone_blocks_the_resume() {
        let dir = tempfile::tempdir().unwrap();
        let run = leaders::new_run_id();
        let mut child = other_leader(
            &run,
            "(trap '' HUP TERM; exec sleep 3) & : > READY; exec sleep 30",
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
        let error = end_for_resume(&rec, grace).unwrap_err();
        reaper.join().unwrap().unwrap();
        assert!(error.contains("nothing was resumed"), "{error}");

        // A record that is not verified (no start time) is never signalled.
        let run = leaders::new_run_id();
        let mut child = other_leader(&run, ": > READY; exec sleep 30", &dir.path().join("ready2"));
        let unverified = Record {
            birth: None,
            ..record(dir.path(), dir.path(), child.id(), &run, "claude")
        };
        let error = end_for_resume(&unverified, Grace::default()).unwrap_err();
        assert!(
            error.contains("not signalled") || error.contains("not verified"),
            "{error}"
        );
        assert!(child.try_wait().unwrap().is_none(), "it was signalled");
        child.kill().unwrap();
        child.wait().unwrap();
    }
}
