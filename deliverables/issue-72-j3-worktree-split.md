# Issue 72, job J3: worktree split (`crates/roomia-core/src/workspace.rs`)

Changed files: `crates/roomia-core/src/workspace.rs` only (code and tests). Nothing committed.

## API (all `pub(crate)`, same visibility as `Worktree`)

```rust
impl Worktree {
    fn create(room, id) -> Result<Self>                 // now also saves <job_dir>/worktree.json
    fn seal(&self, id: &str) -> Result<String>          // all tamper checks + auto-commit, returns head
    fn candidate(&self, project_head: &str) -> Result<Candidate>   // no lock
    fn land(&self, room: &Room, c: &Candidate) -> Result<Landed, LandError>  // exclusive lock
    fn cleanup(&self) -> Option<String>                 // old finish cleanup text
    fn save(&self, path: &Path) -> Result<()>
    fn load(room: &Room, id: &str) -> Result<Self>
    fn finish(&self, room, id) -> Result<Option<String>> // thin wrapper, kept
    // extras: record_path(), id(), base(), changed_paths(head), main_dirty_paths()
}
enum Candidate { UpToDate, FastForward(String), Merge(String), Conflict(Vec<String>) }  // serde, + commit()
struct Landed { from: String, to: String }
enum LandError { HeadMoved(String /*current HEAD*/), MainDirty(Vec<String>), Untracked(Vec<String>),
                 BranchSwitched, Busy(String), Conflict(Vec<String>), Cancelled, Failed(anyhow::Error) }
fn integration_checkout(room) -> Result<IntegrationCheckout>   // .path(), .checkout(sha)
fn list_leftovers(room) -> Result<Vec<Leftover>>   // Leftover { id, path, job_record, state }
enum LeftoverState { Merged, Unsaved, Unmerged, Unreadable(String), PinOnly }
```

## Behavior
- **seal**: verify_admin, verify_objects, branch check, ensure_idle, ensure_visible_index, then base-ancestry, then the auto-commit. Sealing twice returns the same head.
- **candidate**: runs every seal check again and requires a clean worktree. Refuses with "the room branch moved away from the job's starting commit" when `project_head` does not contain the job's base. Imports the head (fsck fetch), then uses `merge-tree --write-tree --name-only --no-messages -z`: exit 1 gives `Conflict(paths)`, with no MERGE_HEAD and neither checkout touched. A clean merge gives `commit-tree` with `project_head` as the first parent.
- **land** (under `Workspace::lock(Exclusive)`):
  - Room checkout checks: on the target branch (else `BranchSwitched`); no merge/rebase/etc. in progress, no `.git/index.lock`, no hidden index entries (else `Busy`).
  - `HeadMoved` when:
    - `Merge`: `sha^1` is no longer HEAD.
    - `FastForward`: HEAD is not between the job's base and `sha`.
    - `UpToDate`: the job head is no longer in HEAD.
  - Then the new dirty rule: `MainDirty` only for dirty or staged tracked paths that are equal to, inside, or around a path in `diff-tree current..candidate`. `Untracked` for untracked or ignored files where the landing adds a path, or a non-directory where it needs a parent directory.
  - Then the cancel check (`Cancelled`), then `merge --ff-only --no-autostash --no-overwrite-ignore`, then the post-check.
- **save/load**: JSON `{version: 1, ...all fields}` at `<state>/worktrees/<roomdigest>-<id>/worktree.json`, which is outside every sandbox mount. `load` checks:
  - Every path, branch and base_ref matches the room and id.
  - git_dir is under `<git>/worktrees/`.
  - The target is under `refs/heads/`.
  - The shared Git directory and objects are unchanged.
  - The alternates file equals the record, and each line resolves to the project's objects.
  - The project still pins `base` at `base_ref`.
- **cleanup** also deletes `worktree.json` before removing the job directory.
- **Integration checkout**: `<state>/worktrees/<workspace digest>.integration/{git,checkout,lock}`.
  - A private bare repo, with alternates to the project's objects and no refs. The Git directory is outside the checkout, so code run there cannot plant Git config.
  - Reused across runs; holds an exclusive file lock while open.
  - `checkout(sha)` runs `checkout --detach --force` then `clean -ffd`: ignored files such as `target/` stay; untracked files and nested repos go.
- **list_leftovers**: lists the room's `<roomdigest>-*` directories and `refs/roomia/worktrees/<roomdigest>-*` pins.
  - `Merged`: the branch is in the target branch and the checkout is clean, including ignored files.
  - `Unsaved`: the branch is merged, but the checkout still holds files.
  - `Unmerged`, `Unreadable(reason)`, and `PinOnly` (a pin with no directory).

## Deviations from the brief and design
1. **Visibility.** The methods are `pub(crate)`, not `pub`, because `Worktree` itself is `pub(crate)`. Callers inside the crate see no difference.
2. **`finish` keeps today's strict dirty rule.** It refuses with "the room checkout has uncommitted changes" when *any* tracked path is dirty, which is the design's `land_when_dirty = "never"`. Only `land` uses the relaxed rule.
   - Reason: the existing CLI test `roomia-cli/tests/mcp.rs::isolated_merge_leaves_the_dirty_main_index_and_working_files_intact` expects the old refusal through the current adapter path, and I may not edit it.
   - When J6 replaces `finish` with the queue, that test must be updated to the new rule.
   - `main_dirty_paths()` is exposed so J4 can implement `never`.
3. **Conflict text.** The error reads "could not merge the job branch cleanly: CONFLICT in a, b", because the existing CLI conflict test looks for "CONFLICT".
4. **`finish` retries.** It rebuilds the candidate up to 2 times on `HeadMoved` instead of failing at once. The old error text is kept as the `HeadMoved` Display.
5. **Extra `LandError` variants:** `Untracked`, `Busy` (operation in progress, index.lock, or hidden index entries), `Conflict`, `Cancelled`, `Failed`. `HeadMoved` carries the current HEAD.
6. **Integration checkout key** is `<workspace digest>.integration`, not `-integration`. Job IDs allow `[A-Za-z0-9-]`, and a room can be its own workspace, so with a dash a job named `integration` would collide.
7. **Worktree changes:**
   - `Worktree` gains an `id` field, used for the merge commit message in `candidate`.
   - `create` saves the record itself.
   - Extra helpers: `record_path`, `id`, `base`, `changed_paths`, `main_dirty_paths`, `Candidate::commit`.
   - Items not yet wired have `#[allow(dead_code)]` with a note; drop the attribute when J4/J6/J7 use them.
8. **Build folder.** Cargo with the `CARGO_TARGET_DIR=/var/tmp/roomia-shared-target CARGO_BUILD_JOBS=4` prefix was refused by the permission layer. I ran plain `cargo`, which used the default target folder (ignored by Git).

## Tests (new, in workspace.rs)
seal_refuses_each_tamper_case (9 cases), candidate_lists_conflicting_paths_without_touching_either_checkout,
land_refuses_when_the_room_branch_moved_after_the_candidate, fast_forward_refuses_a_room_branch_reset_below_the_job_start,
landing_keeps_unrelated_dirty_and_staged_edits (byte-exact dirty file, staged change kept, finish still strict),
dirty_or_staged_landed_paths_block_with_main_dirty, untracked_files_where_the_landing_adds_paths_are_refused,
saved_worktree_loads_and_refuses_changed_alternates, integration_checkout_keeps_ignored_build_output_and_drops_other_files,
lists_leftover_worktrees_by_class. The old tests at the former lines 1231-1554 are unchanged.

## Results
- `cargo test -p roomia-core workspace`: `test result: ok. 41 passed; 0 failed; 1 ignored`
- `cargo test --workspace --no-fail-fast`:
  - roomia-cli main `ok. 43 passed; 0 failed; 0 ignored`; lead `ok. 4 passed; 0 failed; 0 ignored`; statusline `ok. 5 passed; 0 failed; 0 ignored`
  - mcp `FAILED. 68 passed; 1 failed; 0 ignored`. The failure is `sandbox_fixtures_avoid_the_directories_the_sandbox_masks`: "Read-only file system ... /tmp", an environment limit.
  - roomia-core lib `FAILED. 257 passed; 2 failed; 1 ignored`:
    - `tests::sandbox_fixtures_skip_masked_candidates`: the same read-only `/tmp`.
    - `jobs::tests::replacing_chair_six_removes_its_marker_and_preserves_job_history`: panics at jobs.rs:2851. It failed again when run alone, and fails the same way with the original workspace.rs at 83d4397, so it is not caused by this change.
- `cargo clippy --workspace --all-targets`: no warnings.

## Notes for J4/J6
- Order: `seal(id)` → `candidate(&main_head)` → test `candidate.commit()` in `integration_checkout(room)?.checkout(sha)` → `land(room, &candidate)`. On `HeadMoved`, rebuild and retest. On `MainDirty`, `Untracked`, `Busy` or `BranchSwitched`, park the entry. After success, run `cleanup()`.
- For crash recovery, use `Worktree::load(room, id)`. If the head is already in HEAD, `land(room, &Candidate::UpToDate)` returns `Landed { from == to }`.
- Test selection: `changed_paths(head)` gives `base..head`. `head` must have been imported, which `candidate` does.
- Hold the queue lock while using the integration checkout; it also locks itself.
- An untracked `.gitignore` that a test drops in a subfolder can keep files across runs, the same way as build directories.
