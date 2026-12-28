# core-adapter.md — crates/roomia-core/src/adapter.rs

The adapter layer: the shared machinery every agent CLI goes through on its way to a call, and
the `Adapter` trait the per-program adapters (`adapters/<program>.rs`) implement. It turns a
prompt into a child process run under the room's role policy, sandbox and locks, measures what
the agent spent, seals the job's worktree when there is one, and hands the
sealed job to the merge queue. Per-program behaviour (flags, quota readers, login checks) lives
in `adapters/<program>.rs`; this module stays neutral and dispatches by adapter name.

## The parts

- `Adapter` is the trait every program adapter implements: `name`, `call` (one headless turn),
  `interactive_cmd`, `quota`.
- `Effort` is the effort level (`Low`..`Max`, plus `Ultra` for Codex): `ALL`, `name()`,
  `allowed_by(adapter, ceiling)` and `FromStr`. `Config` carries one call's settings — role,
  model, effort, args, timeouts, sandbox and account fields — with helpers `agent`,
  `account_name`, `account_dir`, `matches_account`, `effective_model`, `takes_effort`,
  `check_sandbox_settings`, `apply_role` (which refuses an effort above the role's ceiling and session
  continuation the role does not allow), `env_args`, `model_arg`, `effort_arg`,
  `process_limits`.
- Environment: `restrict_env` keeps only `BASE_ENV` plus the adapter's own prefixes
  (`adapter_env_prefixes`) and whatever the call set explicitly, so credentials from the
  caller's session never reach the child; `primary_env` drops another account's config
  directory and sign-in variables for the built-in `claude`/`codex`; `SecretEnv`'s `Debug`
  prints keys only.
- `Usage`, `CallMetrics`, `MeasuredUsage` carry token counts; `Turn` is one agent reply with
  its session id, text, usage, seconds, warnings, `verification_denials`, `check`
  outcome and `shell_commands`; `Turn::result` builds the JSON the job records, `from_job_result`
  rebuilds a turn from a finished job's result.
- `call(adapter, room, config, prompt, run)` is the entry: `run_call` does the setup, runs
  `run` (the adapter's own call), seals the worktree (`seal_turn`: `harvest_outbox` first, then
  `worktree.seal`, `WorktreeSealFailed` on failure), then `call` enters the merge queue
  (`PendingMerge::new(worktree, head)`, `park_unfinished` when the agent
  declared its work unfinished, else `merge_queue::process_and_fix`) and sets
  `worktree_merge_blocked`.
- Fix rounds (#350): when the queue's tests fail it calls `fix_failed_merge`, which resumes the
  job's session through the adapter's own `call`; `MERGE_FIX` makes `call` take the short path
  `fix_call` / `fix_round` instead of `run_call`. `cannot_fix` says why a session cannot resume.
- Review and conflict rounds: `send_back_for_review` sends the leader's note back to the job's
  author in its checkout and waits; `hand_off_send_back` leaves that to a detached runner
  (`run_handed_off_send_back`) and returns at once; `resolve_merge_conflict` / `resolve_merge_conflict_with` call the
  same agent (`OnConflict::SameAgent`) or the resolver agent to fix conflict markers.
- Spawning: `spawn`, `spawn_checked`, `spawn_checked_observed`, `spawn_checked_stderr`,
  `spawn_until_final`, `capture`, `capture_model_catalog`, `login_check_command`,
  `quiet_exit_code` run a CLI under `ProcessLimits` (hard timeout, idle timeout, output cap);
  `Output` holds status and streams with `ensure_success` (the CLI's own error text) and
  `check_exit`; `CallTimeout::{Idle, Hard}` is the timeout error with its Display text;
  `RESULT_EXIT_GRACE` is how long a CLI may keep running after its final event. `terminate` stops
  a call: the CLI's process group on Linux, everything below the child on macOS
  (`roomia_platform::process::kill_descendants`), then the child.
- Small helpers: `provider_refusal` finds the provider's own refusal in an error chain;
  `json_lines`, `tokens`, `turn`, `command`, `add_draft_dir`, `sandbox_required`,
  `role_command` / `role_command_with`, `require_sandbox`, `record_shell`, `explain_timeout`,
  `merge_warning`, `checkout_call_config`, `mark_interrupted` / `read_interrupted`,
  `worktree_unavailable` (the Git checks that make a job fall back to the shared checkout).

The rest — `SessionRun`, `StoppedRun`, `FixCall` and the session-resume
helpers inside `run_call` — are the state one call carries; read them when a session id or a
stop-at-limit does not land where you expect.

## Order of events in the main flow

`call` resolves the instance and role (`settings.resolve_adapter_role`, the contract refusal
check), applies role caps, takes the agent lock — shared for fresh calls, exclusive while a
call continues a stored session, which also holds `.<agent>.session.lock` — creates the job's
worktree when the role writes the workspace and the room asks for worktrees (`create_with`, or
fall back to the shared checkout with a warning; a fresh call without `from_saved` or `continue`
starts from the pending work `Jobs::pin_parents` finds on its files, records it as `parents` and
tells the agent in the prompt), locks the workspace for the job's access
level, checks account limits and quota before the child starts, then runs the adapter's call.
On the way out it records the call and cost, marks the session interrupted when the call timed
out or a limit stopped it, saves the session id as soon as the CLI reports it
(`SessionRun::set_observed`), seals the worktree, and returns the turn with
the sealed head so `call` can queue the merge.

`Config::worker` holds the instructions of the call's role and, for Claude and Codex, the worker login
and worker folder. Other agents get the instructions in the prompt (`role_instructions`). When the
login is in use, `env_args` points the CLI at it instead of the account's folder, `run_call` binds the
worker folders read-only, and a session saved under another login folder starts fresh with a warning.
See [worker-folders](worker-folders.md).

## What it refuses, and why

A called agent is never the leader `roomia lead` named (`ROOMIA_LEADER` is removed from the
child). Untrusted rooms clear `config.args` (extra arguments follow workspace trust). A role
that cannot edit files cannot run in the conflict checkout; a role that forbids session
continuation refuses `Continue`. Effort above the role's ceiling is refused, and an adapter
that takes no effort for the model drops it. `check_sandbox_settings` refuses flags that need an
enforced sandbox (`--trust`, `--allow-all-tools`) when the mode is not `Required`. A send-back
note asking the agent to run tests is refused because the merge queue runs them. `from_saved`
without a job checkout is refused: the saved work stays on its branch.

## Example caller

```rust
// adapters/claude.rs, Adapter::call: one headless turn through the shared entry
adapter::call(
    self.name(),
    room,
    &self.0,
    prompt,
    |room, config, role, session, prompt| {
        // build this adapter's CLI command, run it under the role's sandbox, return its Turn
        ...
    },
)?;
```

`call` takes `(&str, &Room, &Config, &str, impl FnMut(&Room, &Config, &Resolved, &mut SessionRun,
&str) -> Result<Turn>)` and returns `Result<Turn>`; the merge-queue handoff happens after the
closure returns the turn.
