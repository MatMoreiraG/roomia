# Issue 72 J9: default flip, disk estimate and docs

The room folder `/home/user/lab/project/.roomia/deliverables/` was read-only from this chair, so this report is in the checkout's `deliverables/`. Roomia lands it with the code.

## Measurements (this repository, current code)

These measurements use the real `Worktree::create`, run by the ignored test
`workspace::tests::measure_job_checkouts_of_this_repository`. Rerun it with:
`cargo test -p roomia-core measure_job_checkouts -- --ignored --nocapture`.
The test clones this checkout (358 tracked files, 2.7 MiB of blobs, a 1.4 MiB packed `.git`). It creates three job checkouts and builds with `CARGO_TARGET_DIR` on disk. The machine has 16 cores, and the job checkouts were on tmpfs.

| What | Time | Disk |
|---|---|---|
| Create a job checkout (pin, `clone --shared --mirror`, `worktree add`) | 0.044–0.075 s | 3.7 MiB checkout + 168 KiB private Git dir |
| Cold `cargo build --workspace --all-targets` in a job checkout, own target | 36.8 s (first run 46.2 s) | 1.4 GiB `target/` |
| Same, a second checkout, own target | 32.8 s | 1.4 GiB |
| `cargo test --workspace --no-run` right after the build | 0.1 s | — |
| No-op rebuild in the same checkout | 0.1 s | — |
| Checkout created **after** the build, sharing the first checkout's `CARGO_TARGET_DIR` | 32.6 s | target stays 1.4 GiB |
| Checkout created **before** the build, same shared target | 0.1 s (artifact: its files are older than the outputs, so Cargo's mtime check passes) | — |

This chair's own checkout is a production per-job checkout made by the current code. Its numbers are similar: 3.7 MiB of files and no `target/`. A cold `cargo build --workspace --all-targets` took 35.0 s wall (195 s user), and `target/` grew to 1.4 GiB (1,470,136 KiB). The `cargo test --workspace` run took about 34 s for the tests themselves.

What this means:
- The checkout itself is negligible: about 0.05 s and about 4 MiB per job, because Git objects are shared through the alternate.
- The real cost is build output. Each job that builds pays a cold build of about 35 s and 1.4 GiB, until its checkout is removed after it lands. The integration checkout of the merge queue keeps one more build, which stays warm between merges.
- A shared `CARGO_TARGET_DIR` (design (g)(3)) does not help here. The two workspace crates dominate build time, and they rebuild in every new checkout, so only about 4 s of dependency builds is saved. It also serializes builds on Cargo's lock. I did not add a shared target directory.
- With 4 chairs running builds at once, expect up to about 5 × 1.4 GiB ≈ 7 GiB: four job checkouts plus the integration checkout.

## Changes

- **Default flip.** `RoomPolicy.worktrees` is now `Option<bool>`, and `RoomPolicy::worktrees()` returns `DEFAULT_WORKTREES = true` when room.toml leaves it out (`call_policy.rs`). The template line now reads `# worktrees = true ...; false shares this one under locks` (`roles.rs`).
- **Per-room switch.** `[workspace] worktrees = false` in room.toml keeps the old shared-checkout path with workspace locks, unchanged. The per-call `worktree` option (MCP) and `--worktree[=false]` (CLI) still override it.
- **Quiet fallback for the default** (`adapter.rs`). The fallback warning ("worktree unavailable: …; used the shared checkout") now appears only when the room or the call set worktrees explicitly. Otherwise every call in a non-Git room would warn. A missing `git` binary is now treated as "Git is not installed" and falls back, where it used to fail the call. The test fixtures without Git on PATH exposed this.
- **Disk estimate before the first checkout.** The new functions are `workspace::checkout_estimate`, `CheckoutEstimate::{notice, summary}`, `first_checkout_notice` and `human_bytes`. The estimate counts the tracked bytes and files at HEAD (`ls-tree -r -l`). It adds the disk use of the ignored build directories at the workspace root (`target`, `node_modules`, `.venv`, `venv`, `build`, `dist`), counting hard links once, with a scan cap of 500k entries that turns the figure into a lower bound.
  - `calls::call` shows the estimate once per room, when a call would use a worktree and the room file `.worktree-notice` does not exist yet.
  - The CLI prints `Note: …` to stderr before a blocking call starts.
  - MCP runs that first call in the background with the estimate in `warning`. Quota warnings already work this way, so the leader reads the estimate while the job starts.
  - `roomia worktrees` prints the summary line, and says when worktrees are off for the room.
  - There is no estimate for non-Git workspaces or rooms with worktrees off.
- **Docs.** NOTES.md has a new "Job checkouts" section (behavior, switch, fallbacks, estimate, measured cost). "Workspace locks" now says it applies when worktrees are off or unavailable. "Chairs" covers `merging` without a chair and no lock for isolated jobs. "Local and backlog" covers worker tasks in checkouts and `verify:` after landing. The README "Isolated copies" bullet is also updated.

## Tests

- `call_policy`: `worktrees_default_on_and_each_room_can_turn_them_off`. The default, template and missing-section assertions are updated.
- `workspace`:
  - `checkout_estimate_counts_tracked_files_and_ignored_build_output` checks exact tracked bytes, an ignored `target/` with a hard link counted once, a tracked `build/` not counted, untracked files not counted, and a partial scan.
  - `first_checkout_notice_is_shown_once_and_only_for_git_checkouts`.
  - `human_bytes_uses_binary_units`.
  - `measure_job_checkouts_of_this_repository` is ignored and only produces the measurements above.
- `mcp.rs`:
  - `writing_jobs_use_their_own_checkout_by_default_after_a_disk_estimate`: in a room without the key, the CLI notice comes first, the job runs in its own checkout and lands, the notice is not shown again, and `roomia worktrees` prints the summary.
  - `the_first_mcp_writing_call_returns_the_disk_estimate_before_its_checkout`: the first call goes to the background with the estimate and is accepted, and the second call is sync with no estimate.
  - `the_default_falls_back_quietly_outside_git`.
  - `a_room_that_turns_worktrees_off_gets_no_estimate_and_shares_the_checkout`.
  - `turned_off_and_read_only_calls_stay_in_the_room_checkout` is renamed from `default_mode_…`.
- Existing tests that exercise the shared checkout now set `worktrees = false` explicitly: `WorktreeFixture::new(false, …)`, `continues_jobs_and_reports_per_call_costs`, and `cli_approval_and_unwrapped_git_and_protected_path_audit`. In the first two, the fake agent keeps counters in ignored files of its checkout. The third audits commits in the room's own checkout.

## Verification

`cargo fmt --all --check` and `cargo clippy --workspace --all-targets -- -D warnings` passed. `cargo test --workspace --no-fail-fast` exited 101:

| Target | Result |
|---|---|
| CLI unit | ok, 45 passed |
| CLI lead | ok, 4 passed |
| CLI MCP | ok, 86 passed |
| CLI statusline | ok, 5 passed |
| Core unit | 314 passed, 1 failed, 2 ignored |
| Core doctests | ok, 0 |

The one failure is `jobs::tests::replacing_chair_six_removes_its_marker_and_preserves_job_history` (`jobs.rs:3319`, the unread assertion). J4b, J6 and J7 reported it as an existing failure caused by the inherited `ROOMIA_ROLE`, and it passes with the variable unset. I could not rerun it with `env -u` here, because that command needed approval. The loopback test those reports mention passed in this run.

Before the fixes, the flip alone broke 40 MCP tests. Most failed because the fixtures have no `git` on PATH, which led to the "Git is not installed" fallback. The rest had to opt out as described above.

## Behavior notes for the leader

- After this lands, this room (no `worktrees` key in `/home/user/lab/project/.roomia/room.toml`) uses job checkouts for every writing call. The first such call shows the estimate once, and through MCP that call runs in the background. Add `[workspace] worktrees = false` to go back.
- The `[tests]` section is still empty here, so landed jobs report `accepted_unverified` until `roomia tests detect --write` fills it in or a command is set by hand. With `cargo test --workspace` configured, each merge pays the integration checkout's build: about 35 s cold the first time, then incremental.
- I committed on the job branch as "Give writing jobs their own checkout by default and show a disk estimate first", with no AI trailer. Roomia merges it after the call. Git reported a read-only `packed-refs.lock` after the commit, but the commit and its branch ref were written.
