# Issue 79: Codex cannot start a shell in isolated checkouts

2026-12-04, job x5zns.

## Cause

In an isolated checkout (`worktree = true`) the room is a separate directory from the workspace
(`room.in_worktree`), so `Room::notes_dir()` returns it and `Codex::headless_cmd` passed it as
`--add-dir`. Codex then treats the room as a writable root. Its own bubblewrap creates protected
mount points inside every writable root (`/tmp/.git` in #75; here `.roomia/.aws`). The outer role
sandbox (`platform/linux.rs`, `sandbox_command`) mounts the room `--ro-bind` for isolated
checkouts, so bwrap fails with `Can't create file /home/user/lab/project/.roomia/.aws: Read-only file
system` and no shell command or `apply_patch` runs. Jobs garyz and r1cp8 in the room show it.

The same mismatch applied outside worktrees to roles that may not write the room
(`room_writes = false`, or a deliverables/read-only scope) when the room is separate from the
workspace.

## Reproduction

I could not run the real `target/debug/roomia call codex ... --worktree true` here: running the
debug binary, `codex`, and `git init` outside the checkout all need approval this chair does not
have. Instead the new test reproduces the mechanism with the real sandbox: it builds the outer
isolated-checkout sandbox and runs inside it the nested bwrap that Codex runs (bind a writable root
and mount `/dev/null` over `ROOT/.aws`). With the room as the root it fails with
`Read-only file system`; with the checkout it succeeds. With the adapter fix reverted the test
fails on the `--add-dir` assertion (checked, then restored).

## Fix

- `roles.rs`: `Resolved::room_writable()` says whether the role sandbox mounts a separate room
  writable (workspace scope, `room_writes`, not isolated). `linux.rs` uses it for the room mount,
  so the two cannot drift apart.
- `adapters/codex.rs`: pass the room as `--add-dir` only when `room_writable()` (or no role).
  Codex can still read the room (board, minutes) through the read-only host. Deliverables in an
  isolated checkout already go to `checkout/deliverables`, inside the writable workspace.
- Test: `platform::linux::tests::isolated_codex_gets_no_room_writable_root_the_sandbox_mounts_read_only`
  (room checkout: `--add-dir room`; isolated: none, room `--ro-bind`, checkout `--bind`, nested
  bwrap result as above).

## Merge queue: fixture-only jobs

Commit 954f75c ("Roomia chair job r1cp8", reverted in 79af1bd) landed only
`crates/roomia-core/.tmp*/...` folders: `crate::sandbox_fixture_dir` creates temp dirs in the
crate directory, an interrupted test run left them, and `Worktree::seal` committed them with
`git add -A`. 2bb98a9 already ignores `/crates/*/.tmp*/` here.

- `workspace.rs`: `Worktree::fixture_only_change()` diffs the sealed job (`base..head`, in the
  private Git dir, no renames/external diff). When every change is an added file that lies in a
  `.tmp*` folder or is ignored by the room checkout's current rules (`git check-ignore`), it returns
  the paths.
- `merge_queue.rs`: `run_entry` refuses such a job before testing: state `blocked`, a reason naming
  up to five paths and "nothing landed", worktree kept with the usual recovery steps.
- Test: `merge_queue::tests::a_job_that_only_adds_test_fixture_folders_is_refused` (`.tmp*` only:
  blocked; newly ignored path + `.tmp*`: blocked; source file + `.tmp*`: lands; ordinary new file:
  lands).

## Checks

- `cargo fmt`: clean. `cargo clippy --workspace --all-targets -- -D warnings`: clean.
- `cargo test --workspace --no-fail-fast`: everything passes except
  `jobs::tests::replacing_chair_six_removes_its_marker_and_preserves_job_history`
  (`assertion failed: jobs.overview_with_unread()?.1.is_empty()`, jobs.rs:3319). It fails the same
  way with all five touched files reset to HEAD, so it predates this change; not investigated.

## Not done

- A live Codex call in an isolated checkout (needs approval to run the binaries); worth one
  `roomia call codex "Run echo ok" --worktree true` after merging.
- Codex with a deliverables-scope role still gets `--cd WORKSPACE` with workspace-write while the
  outer sandbox mounts the workspace read-only; the same mount-point failure may happen there.
  Not changed here.
- Mixed jobs (source plus `.tmp*` folders) still land with the junk; only fixture-only jobs are
  refused.
