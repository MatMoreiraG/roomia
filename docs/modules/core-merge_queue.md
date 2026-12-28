# core-merge_queue.md — crates/roomia-core/src/merge_queue.rs

The per-workspace merge queue. A writing job that ran in its own worktree ends with a sealed
job head; this module appends it to a FIFO under `<state>/roomia/workspaces/<workspace
key>.queue/`, waits until the job is the head entry, tests the candidate merge commit in the
integration checkout, and fast-forwards the room branch only when the tests passed **and** the
branch has not moved since the candidate was built. Nothing lands untested or untested-against
a different tree than the one the tests saw.

A FIFO is a first-in-first-out line: entries are served in the order they arrived, and only the
head entry is worked on. A candidate merge commit is the merge roomia prepares between the room
branch and the job head before touching either checkout; the tests run on it, and landing moves
the room branch to exactly the tree that was tested.

## Queue layout

`seq` holds the last sequence number handed out, changed only under `queue.lock`. `queue.lock`
is held briefly to append or remove an entry. `turn.lock` is held by the one process working on
the head entry (its own, or a dead holder's during recovery) and records the holder's PID;
waiting processes poll it so the wait can be cancelled. The Git command that moves the branch holds
it too, so a killed holder's turn stays locked until that Git exits. One file per job,
`<seq>-<room key>-<id>.json`, ordered by the zero-padded sequence; its state is rewritten
atomically before each step, so a later process can tell how far a dead holder got. `batch.json`
is the saved record of a batch, while there is one.

## The parts

- `PendingMerge` is a sealed job worktree waiting to be merged: the worktree and the head
  `seal` returned.
  `PendingMerge::load` reattaches and seals again for crash recovery and `roomia merge retry`.
- `process` queues, waits, tests, lands and records; it **never fails** — every problem is a
  `MergeOutcome`, and an outcome that did not land keeps the worktree and carries its recovery
  text. `process_and_fix` is `process` plus the `[check]` fix rounds (#350): after failed tests
  the job, already out of the queue, takes a chair (`Jobs::begin_fix`), its session resumes with
  the failure digest and it is queued again; it returns `Settled`. `land` is the same for a job
  whose own run has ended (approval, retry, salvage) and finishes the job. `approve_review` runs the merge of an approved review and returns the id, commit, diff
  and outcome. `run_handed_off_approval` is the same merge in the detached runner that
  `Jobs::hand_off_approval` starts for the MCP tool. `park_unfinished` parks a job whose agent declared its work unfinished.
- `MergeOutcome` is what the queue did with one job; `jobs.rs` stores it as an opaque JSON
  value (`Jobs::record_merge`). `MergeState` is its verdict: `WaitingForReview`, `Accepted`,
  `AcceptedUnverified` (landed without running tests, with the reason), `Conflict`,
  `TestsFailed`, `Parked`, `Cancelled`, `NotImplemented`, `Blocked`, `LandedOutside` (the room
  branch got the job's work by another route while it was queued).
- Readers: `status` / `snapshot` report the queue and the room's parked and landed-outside
  merges as `MergeQueueView` (with `QueueHead`, `ParkedMerge`, `OutsideMerge`,
  `QueuedMerge`/`QueuedState`); `job_changes` is `git diff --numstat` of a sealed head,
  read-only; `adds_nothing` says whether the sealed head changes nothing against the room
  branch; `reconcile_dead_outside` records externally landed entries whose queue runner exited;
  `excerpt` cuts failing output to `EXCERPT_CHARS` characters and the room's `excerpt_lines`.
- Renames: `guard_rename` fences appending and the turn during a managed move, `prepare_rename`
  rewrites legacy room paths in entry files while the FIFO is frozen.
- `MergeLog` is `jobs/<id>.merge.log`: every step stamped, and the output of each test command.
- `clean_up_landed` ends every landing that moved the branch, also in a recovery: it keeps the
  checkout when it holds a newer commit than the one that landed (`kept_for_newer_work`), copies
  ignored deliverables to the room and then removes the checkout. It passes the landed commit on, so
  the removal stops at a commit made meanwhile. A problem there is a warning.
- `is_landing` says whether the queue is landing a job, or landed it without a record of that yet:
  its entry is `Landing` and its process lives, someone has the turn, or the branch holds the
  candidate. `Jobs` asks it before a cancel, a close and a dismissal, and refuses them.
- `on_branch` says whether a commit landed. It reads the job's target branch, never `HEAD`, which can
  be detached.
- `run_batch` tests and lands the head entry together with up to three entries behind it (#350 slices
  5b and 6b), when `[merge] batch` is on; it is off by default. `find_batch` collects them in queue order and stops at the first that does not fit
  (`next_member`, `unfit_for_batch`: same room, same branch, a clean merge); it changes nothing about
  them, and with the setting on it writes to the merge log why no batch, or no larger one, forms. `test_and_land` runs the tests and moves the branch. `record_batch` gives every job its
  outcome; `MergeOutcome::batch` names the other jobs. `Batched` says whether there was a batch,
  whether it landed, or whether its jobs went back to the queue.
- `name_culprit` gives the job a failed batch's test output points to, and writes that, or why it
  points to none, to every merge log of the batch. `batch_culprit` collects what each job changed and
  calls `culprit::find_culprit` (`culprit.rs`), which names a job only when every compile error and
  failing test points to it.
- `Entry` keeps what a failed batch decided: `alone` (no batch takes the job again), `part` (it shares
  a run only with entries of the same part) and `blamed` (`Blamed`: the batch it was taken out of and
  why). `Queue::line` is the order entries are worked on: by sequence, with a `blamed` entry right
  behind the last job of its batch that is still queued.
- `batch` is the saved record of several jobs that one merge commit lands together (#350 slice 5a).
  `Member` is one job as it was queued, `Stage` is how far the batch got
  (`Building`, `Testing`, `Landing`, `Landed`), and `Batch` is the handle of the process that holds
  the turn: `create`, `start_tests`, `start_landing`, `landed`, `settle`, `split` and `close`. Each
  stage is saved before the work it names. `split` reduces a batch whose tests failed. `batch::recover`
  finishes the batch of an owner that died.

The rest — `MergeRecords`, `OutsideMerge` bookkeeping, `snapshot_dir`, `checkout_branch`,
`previous_outcome`, `state_name`, `testing_phase`, `describe`, `valid_id`, `unmerged_paths`,
`has_merge_markers`, `abort_conflict` and the `Queue`/`Turn`/`Entry`/`EntryRoom` internals — is
the machinery behind the steps above; read `Queue::append` and `Entry::mark` when an entry
misbehaves.

## Order of events in the main flow

`queue_and_run` first asks `Jobs::request_merge_review` when the job has a review or the room's
`[merge] review` mode is not `None`, and returns `WaitingForReview` while it waits. The rule is in
`Jobs::review_reason`: under `Leader` a job waits only when it left what it declared, under
`Always` whenever it changed something. A job that started from pending jobs (`Worktree::parents`,
#350) then waits in `wait_parents` until the room branch holds each pinned commit, with the reason
as its phase. It has no queue entry meanwhile, so it holds nobody back, and the wait has no time
limit: it ends when the parents landed, when none of those still missing can land any more, or when
the job is cancelled (`Parents`). In the second case `replay_patch` applies the job's own change to
the room head with `Worktree::replay`, and the new commit goes through the review rule again: a job
with a dropped parent always waits for the leader, any other goes on. Then the job appends the entry (`Queue::append` hands out `seq`), then `wait_turn`
polls until this job is entry zero. With the turn it first finishes a batch a dead owner left
(`batch::recover`): when Git shows the candidate on the branch the members are marked done, else they
become ordinary entries again. It then goes on recovering dead holders in front of it (`recover`, at most
`MAX_RECOVERIES` reruns per entry; a dead entry whose job a retry already took over is dropped
instead of rerun), and reports `queued behind <id>` as the job phase. While it waits, the process of
the entry in front can land this job in a batch with its own. The wait then ends with the outcome
that process recorded (`Waited::Landed`).

With the turn and `[merge] batch` on, `run_batch` first tries the entries behind this one. Those that can join are tested
with it as one merge commit (`workspace::batch_candidate`) with the test commands of all, each run
once, and `Worktree::land_batch` moves the branch. When a test command failed, `Batch::split` marks the
entries: the job the failure points to goes alone behind the others, which stay together; without a
name each half stays together. After any other end every entry is marked `alone`. The process then
frees the turn and goes back to `wait_turn`, because another job may be first now. A job that has
nobody to share a run with goes on in the same turn with `run_entry`. It first takes over the commit
the checkout holds now (`Step::adopt_head`); one that is not the queued commit goes through the review
rule again, also when the job needed no review before. So does a commit whose conflict resolution holds
room commits that a reset took off the branch (`Worktree::restores_discarded`, #356), here and after the
tests. A checkout that cannot be read is an error, not an unchanged one. Then it loops: detect a landing outside the queue first, refuse a fixture-only change,
build the candidate on the room head (`Candidate::UpToDate` short-circuits), handle conflicts
by policy (`OnConflict::AskLeader` stops, `SameAgent`/`Resolver` call the agent through
`resolve_conflict`, which first saves the room head with `Worktree::note_resolution`, writes no
conflict markers and leaves the merge commit to roomia),
mark the entry `Testing`, run the test commands in the integration checkout through
`test_runner::run_with_progress` (holding a gate slot and low-memory waits first), re-check
cancellation and review, then mark `Landing` and call `Worktree::land_with_deliverables`. A
`HeadMoved` during tests rebuilds and retests up to `[merge] max_retests`. `finish` turns every
error into an outcome, adds the common fields (`head`, `source`, `log`, `recovery` when nothing
landed), records it with `Jobs::record_merge`, which also marks a landed job done, releases build output and returns; the
`EntryGuard` removes the entry once its outcome is recorded.

## What it refuses, and why

An empty reply with no deliverables and no sealed changes is `Blocked` ("the agent returned an
empty reply and changed nothing"). A job that only adds files in leftover test-fixture folders
or ignored paths lands nothing — such a commit would land junk as its only change. Tests that
fail, time out or are killed by SIGKILL land nothing (`TestsFailed`, with out-of-memory wording
when memory was low); a sandbox that cannot start parks the merge instead of landing untested
(`SandboxUnavailable`). An untrusted workspace lands without tests rather than refusing, with
the reason recorded (`AcceptedUnverified`); no configured test command lands without tests the
same way. A change of documentation only is tested like any other unless `[merge]
skip_docs_tests = true` (default false), which lands it untested (`AcceptedUnverified`). The merge
record's `skipped` names each folder command left out because the root `cargo test --workspace`
runs it, with the reason. `land_when_dirty = "never"` parks when the room checkout has uncommitted changes on
landing paths. A job lands nothing while a parent it started from can still land. When its own change
does not apply without a parent that ended, it is `Blocked` and its checkout and commit stay as they
were. Cancellation during any step before `Landing` lands nothing (`Cancelled`); from then on a cancel
is refused (`is_landing`). A batch lands nothing when its tests
do not pass or when any of its jobs was cancelled, closed or changed. No job is failed for that, also
not the one the output points to: only a run of the job by itself can fail it. Recovery refuses to
take over an entry whose approval was replaced, and blocks an entry that died twice. A batch record
that cannot be read, or that says landed while the branch no longer holds the commit, blocks every
merge of the workspace with the file named in the reason, and `prepare_rename` refuses a rename while
any batch record exists.

## Example caller

```rust
// adapter.rs, call: after the job's worktree sealed, hand it to the queue
let pending = PendingMerge::new(worktree, head);
let settled = merge_queue::process_and_fix(room, &jobs, &id, pending)?;
```

`pending` is consumed, and the caller reads `settled.outcome.state.landed()` to tell a landing
from a block. An error is one of a fix round itself, such as a timeout or a limit.
