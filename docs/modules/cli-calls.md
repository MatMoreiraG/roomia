# `crates/roomia-cli/src/calls.rs`

## Purpose

This module is the CLI's front door for starting agent calls. It turns a name, a task and
an `Options` struct into either a job record plus a running agent, or a refusal that names
the reason. Role policy, model and effort permissions, quota caps and ask levels,
preflight checks, approval cards and failover planning all meet here. `roomia call`, the
MCP `call_agent` tool, plan dispatch and the backlog worker all funnel through `call` (the
worker via `worker_call`); merge-queue helpers (`retry_merge`, `salvage`,
`approve_review`, …) act on jobs after they finish.

## How the parts fit together

- `call` is the orchestrator. It loads a `CallContext` once (room policy, roles policy,
  jobs, the task's request to run tests when `[check]` is on, whether the runner is `detached`),
  then runs the steps below.
- `menu_step` decides whether the call gets the menu of models (`menu.rs`), picks from one, or
  runs. Only a call with `Options::leader` set can get a menu: the MCP `call_agent` of a leader
  and `roomia call` outside a job set it. Plan dispatch, the backlog worker, the garden,
  automatic review and called agents that delegate leave it `None`. `run_call` is the rest of
  the call, once the model is settled.
- `choose_agents` picks the candidates: the session of a continued job (`Continue::Job`),
  the ranked list from `route_task` for `auto`, or the single named instance.
- `plan_attempts` builds one `Attempt` per qualifying agent — a resolved adapter `Config`
  plus account bookkeeping — applying model defaults (`choose_model_row`, `config`), call
  presets (`apply_preset`), the marks of the named model and effort
  (`check_model_permissions`), role authorization (`authorize_attempt`), quota checks and the
  three approval flows (`approve_at_ask`, `approve_role`, `approve_caps`).
- `run_preflight` adds contract, login, quota-reading and checkout checks and refuses an
  explicit call before any job record exists.
- `start_job` builds a `Submission` (plan link, warnings, paths, unread lock, shell
  declaration) and either submits through the detached door (`submit`, one job record plus
  a `job-run` runner; a sync call then waits in `wait_submitted`) or runs inline via
  `jobs.run_sync_with`.
- `execute` is the runner body: it re-verifies each queued attempt still matches the live
  instance, rechecks quota at dispatch, calls the adapter and walks the fallback list.
- `Options` is the input bag every caller fills; `dry_run` collects every refusal and
  pending approval into a `DryRun` report instead of acting.

## Order of events in `call`

1. Load settings, normalize the name, build `CallContext`; clean `expected_shell` /
   `shell_free`. Then `menu_step`: a leader's call that names no model returns here with the
   menu, before any job, chair or approval card.
2. `choose_agents`, then `check_card_reads` (a leader must recently have read each called
   agent's card), then `resolve_from_saved`.
3. `plan_attempts`: per attempt — model/effort resolution and permission, role
   authorization and locks, the primary's quota cap check, quota-ask approval,
   role-above-ceiling approval, time limit approval, warnings.
4. `run_preflight`, then `collect_notices` (warnings, the background decision).
5. If `dry_run`, return the `DryRun` report; otherwise `start_job` → `submit` +
   `wait_submitted` or `run_sync_with` → `execute`.

## Types and functions that matter most

- `call`, `worker_call`, `config`, `PlanMembership::from_mcp` / `from_cli` — the public
  surface.
- `Options` — every knob a caller can set; `interactive` files approval requests,
  `dry_run` previews, `mcp` runs in the background by default; `auto` is derived from the
  name `"auto"`.
- `Attempt` and `PlannedAttempts` — what planning produced; `attempts` is serialized into
  the job plan and rebuilt by `Attempt::from_json` in `run_recorded`.
- `CallContext` — the shared loaded state; `strict` (MCP or detached runner) tightens the
  quota check.
- `DryRun`, `ShellNote` — the preview path and the expected-shell downgrade record.
- `written_reason` is the one reason for model and effort: `model_reason`, else
  `effort_reason`. With it a value marked ask starts at once, and the job keeps it.
- Approval helpers `approve_at_ask`, `approve_role`, `approve_caps` file a
  `call_approval` request and wait up to `call_approval::WAIT`. A standing
  `approvals.accounts` policy decides first. From the leader's MCP connection,
  `Options::approval_prompt` also asks inline. No answer refuses.
- Merge helpers after the job: `retry_merge`, `salvage`, `close_merge`, `approve_review`,
  `send_back_review`, plus `worktrees` / `remove_worktree`. The two review helpers wait in the
  foreground for the CLI; the MCP tools hand the work to a detached runner instead.
- `run_job` is what `roomia job-run ID` does: `Jobs::review_work` says whether the process was
  started for an approved merge or a send-back, otherwise it runs the stored attempts.

## What it refuses and why

- `expected_shell` and `shell_free` together — mutually exclusive declarations.
- Invalid plan links (`from_mcp`, `from_cli`) and a continued job whose account no longer
  matches — a stale continuation would run the wrong identity.
- `from_saved` with `worktree: false` or no saved work — refused before any card, job or
  spend; there is no silent fallback to a clean checkout.
- A bad `worker` name, or `worker` on an agent that has no worker folders. `plan_attempts` asks
  `worker_folders::for_call` for the login and folder of each attempt, see
  [worker-folders](worker-folders.md).
- A named model or effort marked blocked, or one marked ask with no `model_reason` or
  `effort_reason`. The second refusal lists the account's direct models.
- A locked role (`refuse_locked_role`, e.g. one its adapter contract forbids) — refused up
  front; a locked role never generates an approval request.
- A model the account's plan cannot use (`refuse_model_above_plan`) — refused before a
  chair or worktree is taken.
- A prompt that asks to run tests while `[check]` is on and the role is Operator or
  Contributor — the merge queue runs tests itself; the task must not ask the agent to.
- Primary agent at a quota cap or limit (`check_primary_quota`) — explicit calls are
  refused; auto routing skips refused candidates.
- Quota ask level or role above ceiling on an unattended call (`interactive` false) —
  approval only exists while a leader's call waits; nothing substitutes another
  agent or role.
- `Local` agent unavailable now (battery, lid, heat) — refused before a job record exists
  so it never shows as a failed job.
- Any refusing preflight check for an explicit call — "no job was started".
- At dispatch (`execute`), a queued attempt whose agent, account or config changed since
  planning is refused; non-retry-safe errors stop failover; auto gives up when attempts
  run out and reports the collected failures.

## Example caller

```rust
fn ask_agent(room: &Room, agent: &str, task: &str) -> Result<Value> {
    let mut options = Options::default();
    options.interactive = true;
    options.timeout = Some(Duration::from_secs(600));
    call(room, agent, task, options)
}
```
