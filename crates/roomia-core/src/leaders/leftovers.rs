//! Ending a leader before resuming its session elsewhere: which of the processes that still carry
//! its run id are really its leftovers. Used by the app's take-over and `roomia lead --take-over`.

use std::{
    collections::BTreeSet,
    ffi::OsString,
    path::{Path, PathBuf},
    time::Duration,
};

use super::{Ended, Grace, LeftoverProcess, Record, end, wait_for_leftovers_filtered};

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
    pub fn into_resume(self) -> Resume {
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
    end_and_check(record, grace)
        .map_err(|error| format!("could not end the other leader: {error:#}. Nothing was resumed."))
}

/// End `record`'s leader (`end`) and say which of its processes still need attention.
pub fn end_and_check(record: &Record, grace: Grace) -> anyhow::Result<Resume> {
    Ok(match end(record, grace)? {
        Ended::Gone { .. } => Resume::Ready,
        Ended::LeftOver { processes, .. } => resolve(&record.room, processes),
    })
}

/// Retry after the leader's exit was confirmed. Only check the remaining processes.
pub fn check_leftovers(record: &Record, wait: Duration) -> Resume {
    let runners = crate::jobs::running_runners(&record.room);
    let parents = parents();
    let job_processes = process_details(&parents);
    let worktrees = job_worktree_dirs(&record.room);
    let leftovers = wait_for_leftovers_filtered(&record.run, record.pid, wait, |leftovers| {
        let parents = self::parents();
        !filter_leftovers(
            std::process::id(),
            &runners,
            &parents,
            &job_processes,
            &worktrees,
            leftovers.to_vec(),
        )
        .remaining
        .is_empty()
    });
    resolve(&record.room, leftovers)
}

/// Every process as `(pid, parent)`.
fn parents() -> Vec<(u32, u32)> {
    roomia_platform::process::list()
        .into_iter()
        .map(|info| (info.pid, info.parent))
        .collect()
}

/// Split what `wait_for_leftovers` found from the processes that are not the old leader's. The
/// runners of this room's live jobs are read here, so the pure split below can be tested with
/// made-up process trees.
fn resolve(room: &Path, leftovers: Vec<LeftoverProcess>) -> Resume {
    let parents = parents();
    let runners = crate::jobs::running_runners(room);
    let job_processes = process_details(&parents);
    let worktrees = job_worktree_dirs(room);
    filter_leftovers(
        std::process::id(),
        &runners,
        &parents,
        &job_processes,
        &worktrees,
        leftovers,
    )
    .into_resume()
}

/// Split what remains apart from the caller's own processes, this room's jobs and replaced
/// binaries. Pure: all process data (`parents` as `(pid, parent)`) and the worktrees directories
/// are passed in.
///
/// The caller's process tree inherited the run id but is not the old leader's, so it is dropped. A
/// process under a running or merging job runner, a `roomia job-run` process or a job worktree is
/// kept apart: the job owns it and keeps running. Replaced binaries are kept apart too. Neither
/// group blocks the resume.
pub fn filter_leftovers(
    own: u32,
    runners: &[u32],
    parents: &[(u32, u32)],
    job_processes: &[ProcessDetails],
    worktrees: &[PathBuf],
    leftovers: Vec<LeftoverProcess>,
) -> Leftovers {
    let own_tree = tree(parents, [own]);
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
    let job_tree = tree(parents, job_roots);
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

/// What the split reads about a process.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProcessDetails {
    pub pid: u32,
    pub command_line: Vec<OsString>,
    pub cwd: Option<PathBuf>,
}

/// Empty on Windows, as in the app before: only the job runners are told apart there.
fn process_details(parents: &[(u32, u32)]) -> Vec<ProcessDetails> {
    if cfg!(not(any(target_os = "linux", target_os = "macos"))) {
        return Vec::new();
    }
    parents
        .iter()
        .map(|&(pid, _)| ProcessDetails {
            pid,
            command_line: roomia_platform::process::command_line(pid).unwrap_or_default(),
            cwd: roomia_platform::process::working_dir(pid),
        })
        .collect()
}

fn job_worktree_dirs(room: &Path) -> Vec<PathBuf> {
    // If state paths cannot be read, leave these processes in `remaining` rather than exempting
    // them from the user's decision.
    crate::room::Room::open(room)
        .and_then(|room| crate::workspace::process_worktree_dirs(&room))
        .unwrap_or_default()
}

/// Processes that are never the old leader's leftovers: the app itself, a roomia MCP server, and
/// cargo or rustc builds started from the old session. A replaced binary (`... (deleted)`) is
/// recognised by the same names.
fn is_never_leftover(name: &str, command_line: &[OsString]) -> bool {
    let name = name.strip_suffix(" (deleted)").unwrap_or(name);
    matches!(name, "roomia-app" | "cargo" | "rustc")
        || (roomia_program(command_line).is_some_and(|name| name.starts_with("roomia"))
            && subcommand(command_line) == Some("mcp"))
}

fn roomia_program(command_line: &[OsString]) -> Option<&str> {
    Path::new(command_line.first()?).file_name()?.to_str()
}

/// As in the CLI's parse_cli, skip the global room option. A room, account or task
/// named "mcp" or "job-run" must not exempt a live leader or call from confirmation.
fn subcommand(command_line: &[OsString]) -> Option<&str> {
    let mut args = command_line.iter().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--room" {
            args.next()?;
        } else if !arg.as_encoded_bytes().starts_with(b"--room=") {
            return arg.to_str();
        }
    }
    None
}

/// A roomia whose binary an install replaced and that runs no agent. A replaced `call`, `worker`
/// or `lead` can still write to the room, and so can any other replaced program.
fn is_idle_replaced_roomia(name: &str, command_line: &[OsString]) -> bool {
    name == "roomia (deleted)"
        && !matches!(subcommand(command_line), Some("call" | "worker" | "lead"))
}

fn is_job_runner(command_line: &[OsString]) -> bool {
    roomia_program(command_line) == Some("roomia") && subcommand(command_line) == Some("job-run")
}

/// `roots` and every descendant of them in `parents`.
fn tree(parents: &[(u32, u32)], roots: impl IntoIterator<Item = u32>) -> BTreeSet<u32> {
    let mut found: BTreeSet<u32> = roots.into_iter().collect();
    loop {
        let before = found.len();
        let children: Vec<u32> = parents
            .iter()
            .filter(|(_, parent)| found.contains(parent))
            .map(|(pid, _)| *pid)
            .collect();
        found.extend(children);
        if found.len() == before {
            break;
        }
    }
    found
}
