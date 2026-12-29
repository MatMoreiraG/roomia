//! The per-workspace merge queue (issue 72, job J4).
//!
//! A writing job that ran in its own worktree ends with a sealed job head. [`process`] appends it
//! to a FIFO under `$STATE/roomia/workspaces/<workspace key>.queue/`, waits until it is the head
//! entry, tests the candidate merge commit in the integration checkout, and fast-forwards the room
//! branch only when the tests passed and the branch has not moved since the candidate was built.
//! With `[merge] batch` on, up to four jobs, the head entry and those behind it that can join it,
//! are tested once and landed as one merge commit ([`run_batch`], #350). A batch that fails is
//! reduced until the job that broke it is tested by itself.
//!
//! Queue layout:
//! - `seq`: the last sequence number handed out, changed only under `queue.lock`.
//! - `queue.lock`: held briefly to append or remove an entry.
//! - `turn.lock`: held by the one process that works on the head entry (its own, or a dead
//!   holder's during recovery). It records the turn holder's PID. Waiting processes poll it,
//!   so the wait can be cancelled. The Git command that moves the branch holds it too, so it stays
//!   locked until Git exits when the holder is killed meanwhile.
//! - `<seq>-<room key>-<id>.json`: one [`Entry`] per job, ordered by the zero-padded sequence.
//!   Its state is rewritten atomically before each step, so a later process can tell how far a
//!   dead holder got.
//! - `batch.json`: the one batch of entries the turn holder lands together, while there is one
//!   (see [`batch`]).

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
pub(crate) use git::is_landing;
pub(crate) use land::{Settled, process_and_fix};
pub use land::{
    approve_review, approve_review_by, land, park_unfinished, process, revert_job,
    run_handed_off_approval,
};
pub use merge_log::excerpt;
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
