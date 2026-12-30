//! The per-workspace merge queue (issue 72, job J4).
//!
//! A writing job in its own worktree ends with a sealed job head. [`process`] appends it to a FIFO under
//! `$STATE/roomia/workspaces/<workspace key>.queue/`, waits until head, tests the candidate merge commit in the
//! integration checkout, and fast-forwards the room branch only when tests passed and the branch has not moved since
//! the candidate was built. With `[merge] batch`, up to four jobs (head and joinable followers) are tested once and
//! landed as one merge commit ([`run_batch`], #350). If a failure names one job, that job can go
//! directly to repair (#339). The remaining jobs are tested together again.
//!
//! Layout: `seq` (last number, under `queue.lock`); `queue.lock` (brief append/remove); `turn.lock` (held by the one
//! process on the head entry or recovering a dead holder; records its PID, polled so waits cancel; the Git branch move
//! holds it too, staying locked until Git exits if the holder is killed); `<seq>-<room key>-<id>.json` (one
//! [`Entry`] per job by zero-padded sequence, state rewritten atomically before each step); `batch.json` (the batch
//! the holder lands together, while one exists, see [`batch`]).

use roomia_platform::fs::FileLock as _;
use std::{
    collections::BTreeSet,
    fs::{self, File, OpenOptions, TryLockError},
    io::{self, BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{self, Command},
    thread,
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use chrono::{SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
#[cfg(all(test, unix))]
use serde_json::json;

use crate::{
    adapter, admission,
    call_policy::{LandWhenDirty, MergePolicy, OnConflict, ReviewMode, RoomPolicy},
    check::{self, CheckRun, GateOutcome, GateState, Next},
    culprit::{self, Culprit},
    jobs::{self, Jobs, ParentState},
    landed_outside::{self, OutsideLanding},
    platform, registry,
    room::{Room, atomic_write},
    room_identity::RoomId,
    room_locator,
    state::{self, UnlockOnDrop},
    test_runner::{self, CoveredCmd, RunOpts, TestCmd, TestOutcome, TestState},
    trust,
    workspace::{self, Candidate, DroppedParent, LandError, MergeSource, Parent, Worktree},
};

/// The excerpt sent to the leader never exceeds this many characters, whatever
/// `[merge] excerpt_lines` says.
pub const EXCERPT_CHARS: usize = 2000;
/// Why a documentation-only change lands untested (#350).
const DOCUMENTATION_ONLY: &str = "tests skipped: the job changes only documentation (Markdown \
     and docs/ pages) that no Rust source includes at compile time; landed without tests";
/// Lines of output kept per test command for the merge log.
pub(crate) const LOG_TAIL_LINES: usize = 5000;
/// How often a waiting process looks at the queue again.
const POLL: Duration = Duration::from_millis(50);
/// How often a job that waits for a job it started from looks at the room branch again (#350).
const PARENT_POLL: Duration = Duration::from_secs(1);
/// How long a gate held for low memory sleeps before it looks again (issue 245).
const MEM_HOLD_SLEEP: Duration = Duration::from_secs(5);
/// The longest a gate is held for low memory in total; after that it starts anyway.
const MEM_HOLD_MAX: Duration = Duration::from_secs(10 * 60);
/// A dead holder's entry is run again this many times before it is blocked.
const MAX_RECOVERIES: u32 = 1;

mod git;
mod group;
mod land;
mod merge_log;
mod pipeline;
mod queue;
mod run_entry;
mod step;
#[cfg(test)]
#[cfg(unix)]
mod test_support;
mod turn;
mod types;
mod view;

/// The saved record of a batch (#350): several queued jobs that one merge commit lands together.
///
/// The process that holds the turn owns the batch. Each member keeps its queue entry until its
/// landing is recorded, and the record is saved before anything it describes can happen. So a
/// record found with the turn free belongs to an owner that stopped, and [`recover`] can tell from
/// it and from Git whether the batch landed.
mod batch;

pub use git::adds_nothing;
pub(crate) use git::{is_landing, landed_candidate};
pub(crate) use land::{Settled, process_and_fix};
pub use land::{
    approve_review, approve_review_by, land, park_unfinished, process, revert_job,
    run_handed_off_approval,
};
pub(crate) use merge_log::note_runner_end;
pub use merge_log::{excerpt, runner_ended, watch_runner};
#[cfg(any(
    windows,
    target_os = "macos",
    all(target_os = "linux", target_env = "gnu")
))]
pub(crate) use queue::{guard_rename, prepare_rename};
pub(crate) use types::MergeRecords;
pub use types::{
    MergeOutcome, MergeQueueView, MergeState, OutsideMerge, ParkedMerge, PendingMerge, QueueHead,
    QueuedMerge, QueuedState, TestSummary,
};
pub use view::{job_changes, snapshot, status};
pub(crate) use view::{reconcile_dead_outside, snapshot_dir, snapshot_with_records};

use git::*;
use group::*;
use land::*;
use merge_log::*;
use pipeline::*;
use queue::*;
use run_entry::*;
use step::*;
use turn::*;

pub(crate) fn note_repair_recovery(room: &Room, id: &str, message: &str) {
    MergeLog::new(room, id).line(message);
}
