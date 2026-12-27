# core-workspace.md — crates/roomia-core/src/workspace.rs

One job, one Git checkout. This module gives every writing job its own Git worktree in
roomia's state folder, seals what the agent changed into commits on a private branch, works
out what landing the job would do to the room branch **without touching it**, lands it under
an exclusive lock, and removes the checkout afterwards. It also keeps work when a job stops
at a limit, lists leftovers after a crash, estimates disk use before the first checkout, and
records who changed what in the shared workspace so a role audit can blame the right job.

## The layout

A Git worktree is a second checkout of one repository that shares the repository's objects; an
alternates file (`objects/info/alternates`) lets one repository read another's objects without
copying them, which is why every job checkout shares the project's Git objects and adds nothing
to disk for history. A pin is a ref roomia writes (`refs/roomia/worktrees/<key>`) so the
project keeps the job's starting commit reachable even if the room branch is rewritten.

Paths come from the room and the job id only, never from files the job could write, so a saved
record cannot point a later process somewhere else (`Layout::for_key`). One job owns
`<state>/worktrees/<room key>-<id>/checkout`, a private Git directory at `<job_dir>/git`, a
branch `roomia/<key>/work`, a starting-commit pin at `refs/roomia/worktrees/<key>`, and a
record file `worktree.json` (`RECORD`, version `RECORD_VERSION`) beside the checkout that
`Worktree::load` reattaches with. `job_checkout` looks the checkout up for display without
creating anything.

## The parts

- `Worktree` holds the paths, the branch names, and the `kept` untracked leftovers the last
  seal left for review. `create_from` builds it: a `--shared --mirror` clone of the project
  into the private Git directory (remote removed, project config included, `core.bare=true`),
  then `git worktree add -b <branch> <checkout> <start>`, then `prepare_outbox` which creates
  `.roomia-outbox` (`OUTBOX`) in the checkout and lists it in the Git `info/exclude` there.
  `create_from` also takes `saved: Option<&SavedStart>` so a job can start from another job's
  saved work (`from_saved`, C13) and keep that job's base.
- Pending parents (#350): `pin_parents` picks the pending jobs whose sealed commits changed a file
  the new job declared it writes and imports those commits; `create_with` (which `create_from`
  calls with none) merges them into the start with `stack`, oldest first, or starts from the room
  branch alone when they do not merge cleanly. `base` is that merged start, so every diff of the
  job leaves the parents' work out; `room_base` is the room commit under it. `Parent` names the
  job, its commit and its base, and `unlanded_parents` tells which of them the room branch does
  not hold yet. `replay` moves the job onto a room commit without its parents: it applies
  `base..head` there as one commit, or returns the paths where it does not apply and changes
  nothing. `dropped_parents` names the parents that did not land, `BEFORE_REPLAY` keeps the old
  head, and `resume_replay` finishes or takes back a replay whose process died.
- `note_resolution` saves the room commit a conflict is about to be resolved on, and `resolved_on`
  gives the last one that both a commit and the target branch hold. The review rule and the review
  diff start there, also after a crash. `discarded` tells that the branch lost such a room commit in
  a reset, and `restores_discarded` that landing a commit would bring one back, which needs a review
  (#356). A replay clears the list.
- `require_git_repository` is the gate: `roomia init` never runs `git init` (the desktop app's
  New room does, in an empty folder only), and worktree mode needs the workspace to be the
  checkout root on a checked-out branch with a commit.
- `seal` is the commit half of finishing: after the tamper checks it commits tracked changes,
  then untracked files inside the call's declared `paths`, and keeps every other untracked
  file in the checkout (`commit_uncommitted`). An index addition outside the declared paths is
  unstaged so it stays an undeclared leftover.
- `candidate` / `candidate_for` compute what landing would do: `Candidate::UpToDate`,
  `FastForward(String)`, `Merge(String)` (an unreferenced `commit-tree` merge with the room
  branch as first parent), or `Conflict(Vec<String>)` from `git merge-tree --write-tree`, all
  without locks and without touching either checkout. `holds_job_work` (with `Holds::Nothing`,
  `Commits`, `Changes`) tells whether the room branch already holds the job's work, shared
  with the landed-outside check so both agree.
- `land` / `land_with_deliverables` fast-forward the room branch under
  `Workspace::lock(room, Access::Exclusive)`, refusing when the branch moved since the
  candidate was built (`LandError::HeadMoved`), when the room checkout is dirty on a path the
  landing changes (`MainDirty`), when an untracked file stands in the way (`Untracked`), when
  the checkout switched branches (`BranchSwitched`), when Git is busy there (`Busy`), on
  conflicts (`Conflict`), or when the job was cancelled (`Cancelled`). `LandError::Failed`
  wraps any other error; `Landed { from, to }` says what moved. The last look for a cancel and the
  fast-forward run under the jobs lock, so a cancel comes before both or after both. Git gets the
  merge queue's `turn.lock` as standard input (`worktree_git_holding`) and keeps it locked until it
  exits, also when roomia is killed meanwhile.
- `batch_candidate` builds the one merge commit that lands several sealed jobs (#350), or `None` when
  they do not merge cleanly one after the other. `land_batch` lands it with the same checks as `land`,
  and refuses when any of the jobs was cancelled, closed or changed.
- `finish` seals, then `integrate` loops: rebuild the candidate while the branch moves
  (`HeadMoved` retries up to twice without a queue), keep deliverables, land, cleanup.
- `cleanup_with_deliverables` removes the worktree, its private Git directory and
  the pin, after copying the room's deliverables with `keep_deliverables`; a failure returns
  the manual steps instead of failing silently. It takes the commit that landed and stops when the
  checkout or the job branch holds another one (`ensure_still_at`), which it checks again right before
  the checkout goes and before the private Git directory goes. `deliverable_paths` lists the files to
  copy for a job that landed no commit, `landed_deliverables` for one that did: it leaves out declared
  folders, where only build output is still untracked. Both count the files named in `access.edit` and
  `access.move` (`access_files`).
- Saved work: `save_stop` (a job stopped at a limit, C13) stages the changed paths, scans the
  staged diff for secrets, email addresses and foreign home paths (`scan_saved_diff`), commits
  as roomia, imports the head, writes `<room>/saved/<id>.patch` (`SAVED_DIR`), and returns
  `SavedWork`. `save_review` keeps sealed changes on the saved-work branch instead.
  `saved_branch`, `saved_branch_at` and `recovery_for` serve `roomia job ID --recover`.
- Leftovers: `list_leftovers`, `Leftover`, `LeftoverState` (`Merged`, `Unsaved`, `Unmerged`,
  `Unreadable(String)`, `PinOnly`) and `Removal::plan` / `Removal::remove`, which
  `roomia worktrees remove` uses and which refuse a queued or running job.
- Attribution: `Workspace::start` opens a `Call` under the workspace lock; `Call::finish` and
  `ReadOnlyCall::finish` return `Report` with `blame`, `commit_blame`, `committed`,
  `overlapped` and `unchanged`, so a job is blamed only for changes no other running job and
  no leader write can explain. `Ledger` and `Participant` are the state behind it.
- Disk: `checkout_estimate`, `CheckoutEstimate::notice` (shown once per room via
  `first_checkout_notice`), `LOW_DISK_BYTES`, `low_disk`, `disk_warning_off` and `disk_warning`.
- `IntegrationCheckout` / `integration_checkout` give the merge queue one detached checkout per
  workspace, outside the user's folder, holding a lock for its lifetime.

The rest — `sealed_numstat`, `merge_numstat`, `sealed_git`, `MergeSource`, `path_chunks`,
`ChangedFile`, `git_scope`, `room_checkout_dirty`, `changed_in_checkout`,
`job_checkout_dirs`, `process_worktree_dirs`, `storage_key`, `is_ancestor`, `git_command`,
`WorktreeMounts`, `mounts`, `report`, `review_diff`, `review_base`, `started`,
`main_dirty_paths`, `fixture_only_change`, `ensure_no_untracked_files`, `changed_paths`,
`rust_diff`, `sealed_paths` and the rename-journal helpers — are small readers and checkers the callers
above use; read them when a command misbehaves.

## Order of events in the main flow

`create_with` pins the starting commit, clones, checks out the job branch, prepares the outbox
and saves the record; the agent works in the checkout; `seal` verifies admin and objects,
commits tracked work plus declared untracked files; `candidate` imports the head and computes
the merge; `land` locks the workspace, re-checks the branch, merges `--ff-only` and returns
`Landed`; `keep_deliverables` copies the room's deliverables; `cleanup_with_deliverables`
removes the checkout, pin and state. On any refusal before landing the worktree stays and
`recovery()` prints the manual Git steps.

## What it refuses, and why

The job can write its own Git admin directory, and roomia runs Git there outside the sandbox,
so `verify_admin` refuses a redirected `commondir`, `gitdir` or `.git` file, and any
`config.worktree` (per-worktree filters, hooks, fsmonitor that Git would execute). It refuses
skip-worktree or assume-unchanged index entries (`ensure_visible_index`), an in-progress Git
operation (`ensure_idle` checks `MERGE_HEAD`, `CHERRY_PICK_HEAD`, `REVERT_HEAD`,
`rebase-apply`, `rebase-merge`, `sequencer`), nested `.git` folders at cleanup
(`ensure_no_nested_git`), symlinked deliverable folders (`plain_dirs`), redirects of the
deliverable or checkout path, changed object alternates, a branch that no longer descends from
its starting commit, and secrets or personal data in a saved diff (`blocked_by_scan`).
`candidate_for` and `land_with_deliverables` refuse a job while one of its parents is not on the
room branch, because landing the job would land that work with it. Before
landing it refuses untracked leftovers the seal kept (`ensure_no_untracked_files`) and dirty
tracked paths in the room checkout (`main_dirty_paths` with `land_when_dirty = "never"`).

## Example caller

```rust
// adapter.rs, run_call: a job revising its own work reattaches to its kept checkout
let worktree = Worktree::load(room, &job)?;
```

`load` takes `(&Room, &str)` and returns `Result<Worktree>`, re-checking every path against the
room and the job id before it hands the checkout back.
