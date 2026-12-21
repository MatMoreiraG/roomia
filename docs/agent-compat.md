# Agent compatibility

## 1. The standard for delegated calls

I, J and S mean intern, junior and senior. Parentheses give the default ceiling before room settings or approval.

| Agent | Roles and shell | Effort | Model and Free plan | Errors and silence | Resume | Usage and cost | Quota source |
| --- | --- | --- | --- | --- | --- | --- | --- |
| Standard | Only S may have a shell. Refuse unsafe roles. | Omit an unsupported setting and tell the caller. | Use the request, account default, then CLI default. Check known limits before launch. | Name the cause and a safe retry. Reject blank replies. Distinguish idle from elapsed time. | Save the ID early. Resume only on the same account with permission. | Count each turn once, including measurable failures. | Report the window, reset and freshness. Mark estimates and unknowns. |
| codex | I J S (J), shell feature off below S | Reasoning config, catalog levels | Cached list. Free excludes ultrafast. | Failed turn or rollout error. Private review suppresses raw output. | `exec resume ID` | Cumulative totals, per-call difference and rollout fallback | Session events or app-server, 5 h and weekly |
| claude | I J S (J), deny Bash and Monitor below S | `--effort` | CLI default. Free excludes Fable. | Failed result or rejected 5 h window. Final result gets 30 s exit grace. | `--resume ID` | Result or distinct messages, including cache writes and reads | Rate events and status line, 5 h and weekly. Refresh can spend. |
| agy | I S (I), inline input for I, sandbox for S | Suffix wins. Some models take [`--effort`](https://antigravity.google/docs/cheatsheet/). | Free includes hydrogen, excludes neon and carbon | Streamed steps, final result, 429 or empty reply | `--conversation ID` | Final input, cache reads and output | `/usage` by family, 5 h and weekly. Fallback probe can spend. |
| opencode | I J S (J), deny shell and use `/bin/false` below S | Select `#variant` in the model | First available account row, else [CLI default](https://opencode.ai/docs/cli/commands). Zen free list or another provider. | Error event, free cooldown or provider balance | `--session ID` | Sum finished steps, including cache and reasoning | Provider status or free-limit history and local stats estimate |
| copilot | I J S (J), deny shell below S | Explicit non-auto model only. Max maps to xhigh. | Free uses `auto` | Model error, last stderr error or monthly credits spent | `--resume ID` | New session records, premium requests and AI credits | Monthly GitHub counter or ledger estimate |
| cursor | S (J, so every call asks until routing.toml raises it), ask mode for reading | Model ID only | CLI defaults to auto. Roomia Free allows composer-2.5 and refuses explicit auto. | Error result or usage limit. One final JSON reply. | `--resume ID` | Result including cache reads and writes | `agent usage`, remaining converted to used, 10 min cache |
| devin | S (J, so every call asks until routing.toml raises it), normal for reading | Model ID only | Listed IDs. Free accepts `swe-2-flash` and `swe-2-flash-medium`. | Stop after three confirmation refusals. Check quota errors even on exit zero. | `--resume ID` | Session export and final metrics | Interactive `/usage`, daily and weekly, 5 min cache |
| local | I (I), OpenCode shell restrictions | None | Defaults to `local/local` | Check server and power. Stop on lost availability. | I cannot resume | OpenCode step counts | No provider quota |

## 2. What works now

- `read_only: true` removes writes. Even private Linux [Codex reviews](https://developers.openai.com/codex/cli/reference/) keep the shell off below senior. [Claude](https://code.claude.com/docs/en/cli-reference), [OpenCode](https://opencode.ai/docs/permissions/) and [Copilot](https://docs.github.com/en/copilot/reference/copilot-cli-reference/cli-command-reference) restrict tools. Cursor trust and force, Copilot blanket approval, Claude's Cargo allowlist and Devin dangerous mode require enforced isolation. Devin uses smart mode for other writes.
- CLI and MCP warn when they drop explicit effort. OpenCode keeps the chosen variant and checks the base model against the Free list. Unsupported defaults and presets disappear quietly. Typos, disallowed catalog levels and role violations still fail. Overriding an account default model, or an effort below its default, needs `model_reason`; a role above the agent's highest role needs `role_reason` and an effort above the account's default effort needs `effort_reason`, in the same way. Room lists outrank caches. The plan check passes unclassified models. It treats unlisted Zen models as paid and only accepts `auto` for Copilot Free (`plans.rs`).
- Dry runs check the sandbox settings for agy senior and for Cursor and Copilot workspace writes before asking for approval. Launch rechecks the actual flags. Read-only and deliverables scopes force isolation. agy senior also requires the configured mode to be required, even for reviews.
- Either output pipe or watched file activity resets idle time (default 600 s). Wall time stays capped at 900 s for intern and 3600 s otherwise. Only Claude can finish before exit. [agy streaming](https://antigravity.google/docs/cli/headless/) reports progress and the session ID early.
- Intern starts fresh. Junior and senior can continue by job or latest session. On measured context overflow, Codex and supported Claude versions can compact. Otherwise Roomia starts fresh with a summary when available. Cursor and Devin resume headlessly only.
- `adapter.rs::provider_refusal` distinguishes typed provider refusals from Roomia caps. A refusal before work means `limit_hit`. After workspace edits, `stopped_at_limit` preserves work. Codex failed turns have no typed quota refusal here. Live share checks cover Codex, Claude and externally refreshed agy readings.

### Codex review shell and #181

The role wins. `crates/roomia-core/src/adapters/codex.rs:185-191` sets `features.shell_tool=false` for intern and junior before considering private review. This supersedes the part of #181 that gave those roles a shell. Senior keeps the bounded shell. The isolation work still applies to all three roles when Linux, senior enabled, read-only scope and no write actions select private review (`adapters/codex.rs:107-112`). `platform/linux.rs:482-502` builds and probes the wrapper with the private mounts from `platform/linux.rs:685`. Its launcher runs independently of the agent's shell tool. See the tests at `adapters/codex.rs:1138` and `platform/linux.rs:1638`, relative to `crates/roomia-core/src/`.

A read-only Codex call also turns off `features.apps` and `features.browser_use_external`, so it cannot reach the account's connected apps or account-level MCP tools (which can send room content to outside services). `allow_connected_apps = true` in the agent's routing.toml entry lifts this in a trusted room.

## 3. What stays different

### Could improve later

- Validate effort inside model IDs and suggest a model from the account's catalog. Check actual plan data where available. If every enabled OpenCode row is unavailable, a named call still tries the first eligible row and warns even in a dry run.
- Capture structured errors and resets when a CLI returns only a status, especially Codex. Show missing token fields as unknown instead of zero. Verify whether Devin prompt totals include cache reads.
- Quiet thinking can outlast the idle timer. Show the last documented progress event. Silence alone cannot identify a hang.
- Local's intern ceiling is Roomia policy (`agent_limits.rs`). Verify editing and resume per backend before widening it. OpenCode and Copilot already support approved senior calls where enabled.

### Cannot unify with the current interfaces

- Roomia's `platform/linux.rs::sandbox_command` controls mounts and network access. Even `codex_review` starts a shell for its launcher. Read-only mounts cannot prevent child execution. Required mode fails closed on setup errors (`platform/mod.rs::sandbox`).
- [Cursor ask mode](https://cursor.com/changelog/cli-jan-16-2026) promises no edits. The CLI reference redirects and `cursor.rs::ensure_role` has no verified shell-off switch. [Devin permissions](https://docs.devin.ai/cli/reference/permissions.md) govern approval. Its [flags](https://docs.devin.ai/cli/reference/commands.md) offer no equivalent shell removal. Use `role: senior, read_only: true` only when shell access is acceptable.
- agy tools need skipped prompts here. [Always proceed](https://antigravity.google/docs/cli/headless/) gives no shell-off guarantee under that override. Roomia refuses junior and requires `sandbox = "required"` plus home `hide-secrets` or `private` for senior (`agy.rs::check_tool_role`).
- Providers control model access and usage fields. Roomia cannot grant paid models or infer exact balances from local counts. See `plans.rs` and `src/quota/`.

### Proposed card edits only

Line numbers refer to `crates/roomia-core/agents/` before edits.

- `codex.md` replace 8 with “- Intern and junior have no shell, even in read-only reviews. For Git commands use senior with `read_only: true`.”
- `claude.md` replace 10 with “- Intern and junior have no Bash or Monitor. Intern caps effort at medium and starts a fresh session.”
- `agy.md` replace 6 with “- Give intern all input inline. An empty reply fails the call. Use senior for tools.”
- `agy.md` add after 8 “- Progress resets the idle timer. Check the job log before raising `timeout` for a quiet review.”
- `opencode.md` replace 1 with “summary: Reviews and small edits. Check the selected provider and its quota.”
- `opencode.md` replace 4 with “- Use a listed free model for reviews and simple edits when its provider has quota.”
- `opencode.md` replace 6 with “- Choose a listed `provider/model#variant` when needed. Roomia ignores separate effort.”
- `copilot.md` replace 5 with “- Roomia logs available session token counts, premium requests and AI credits.”
- `copilot.md` replace 8 with “- Check the last CLI error and `quota` for the monthly reset before retrying.”
- `cursor.md` replace 5 with “- Senior only. For reviews use `read_only: true`. Writing with `--force` requires the sandbox.”
- `cursor.md` add after 6 “- On Free, omit the model for the CLI default or pick a listed free ID such as `composer-2.5`. Roomia refuses explicit `auto`.”
- `devin.md` add after 4 “- Three consecutive approval refusals stop the call. Check the sandbox before retrying a write.”
- `local.md` replace 1 with “summary: Local inference for small batch jobs. No provider quota.”
- `local.md` replace 3 with “- Use OpenCode with a local llama.cpp or LM Studio server. The control helper is optional.”
- `local.md` replace 5 with “- Check the server’s context window and speed.”
- `local.md` replace 7 with “- Intern only. Omit effort and continuation. Pick another agent for workspace edits.”
- `leader.md` replace 14 with “- Pass estimate in minutes and reason. Use account defaults unless the task needs a different model or supported effort.”
- `leader.md` replace 21 with “- Explain a change from account defaults in `model_reason`. Keep the task reason separate.”
- `leader.md` add after 23 “- Check `agent_manual` for allowed roles. Read-only keeps the role's shell permissions. Never raise the role just to bypass a refusal.”

## 4. Reading a dry run

`roomia call --dry-run` and `call_agent` with `dry_run: true` return `role_check` for the primary agent. It reads `accepted` when the room enables the role and the adapter supports it. Otherwise it gives the refusal text. An accepted role can still require approval above the account ceiling. Check `asks` and `refusals` separately. A weekly cap or stale reading leaves the role verdict visible.

`contract.shell` reports the role permission. Codex alone adds `contract.shell_enforced_off`. The preview and command builder share `Codex::shell_enforced_off` at `crates/roomia-core/src/adapters/codex.rs:103-105`. True means the adapter passes `features.shell_tool=false`, including in private reviews. False means the adapter does not force the tool off. A preview cannot confirm which tools a running CLI exposes.

For OpenCode with explicit low effort, the complete warning occupies one entry in `warnings`, even when the model also has a catalog warning.

```text
opencode: ignored effort low. This model has no separate effort setting.
```

## 5. Merge gate coverage

Rows use their original order within each section. Tests are in `crates/roomia-cli/tests/mcp.rs` unless a core adapter file is named. The Linux fixtures use temporary homes and fake executables. Failure cases run as jobs so tests can inspect their status, saved work and costs.

### Roles and separate effort

`compatibility::preview_roles_and_effort` covers all 24 rows. Each range is intern, junior, senior in order. All calls request read-only access. The fixture uses the default ceilings. `compatibility::preview_role_with_quota` also checks Claude at 96% with a 90% weekly cap, a stale reading, and a disabled role alongside model, installation and quota refusals.

| Rows | Agent | Accepted roles | Refused roles | Separate effort |
| --- | --- | --- | --- | --- |
| 1–3 | codex | I J S | — | Keep low, force shell off for I J |
| 4–6 | claude | I J S | — | Keep low |
| 7–9 | agy | I S | J | Keep hydrogen-low, warn on medium |
| 10–12 | opencode | I J S | — | Warn on low, keep the model unchanged |
| 13–15 | copilot | I J S | — | Warn on low for auto |
| 16–18 | cursor | S | I J | Warn on low for S |
| 19–21 | devin | S | I J | Warn on low for S |
| 22–24 | local | I | J S | Warn on low for I |

### Defaults, limits and isolation

| Row | Behavior | Test |
| --- | --- | --- |
| 1 | Codex intern effort above medium and exhausted quota | `a_dry_run_starts_no_job_spends_nothing_and_lists_every_refusal` |
| 2 | Codex junior leaves model and effort unset | `compatibility::preview_defaults` |
| 3 | Overriding a Codex account default requires model_reason | `leader_model_override_needs_model_reason_and_approval_from_call_defaults` |
| 4 | Codex Free refuses ultrafast | `compatibility::preview_plan_limits` |
| 5 | Claude Free refuses Fable | `compatibility::preview_plan_limits` |
| 6 | Review kind forces read-only | `compatibility::preview_defaults` |
| 7 | agy Free refuses neon | `compatibility::preview_plan_limits` |
| 8 | agy senior refuses a real home before approval | `compatibility::preview_isolation` |
| 9 | OpenCode skips a limited provider and silently drops preset effort | `opencode_model_rows_skip_a_provider_without_balance` |
| 10 | All rows unavailable selects the first and warns | `opencode_model_rows_skip_a_provider_without_balance` |
| 11 | Free variant preserved with an effort warning | `compatibility::preview_plan_limits` |
| 12 | Paid base refused even with a variant | `compatibility::preview_plan_limits` |
| 13 | Invalid effort refused on OpenCode | `compatibility::preview_plan_limits` |
| 14 | Room model list outranks allow_unknown_model | `compatibility::preview_plan_limits` |
| 15 | Copilot Free suggests auto | `compatibility::preview_plan_limits` |
| 16 | Paid Copilot previews max and sends xhigh | `compatibility::preview_plan_limits`, `copilot.rs::builds_headless_args_session_model_and_effort` |
| 17 | Copilot write refuses best-effort isolation | `dry_run_checks_sandbox_settings_before_approval_and_reports_dropped_effort` |
| 18 | Cursor Free refuses auto | `compatibility::preview_plan_limits` |
| 19 | Cursor write refuses sandbox off | `dry_run_checks_sandbox_settings_before_approval_and_reports_dropped_effort` |
| 20 | Devin Free accepts flash-medium and isolated writes use dangerous mode | `a_model_the_free_plan_cannot_use_is_refused_before_a_job_exists`, `devin.rs::a_sandboxed_writing_command_passes_dangerous_and_in_process` |
| 21 | Devin Free refuses flash-high and lists both alternatives | `a_model_the_free_plan_cannot_use_is_refused_before_a_job_exists` |
| 22 | Local intern cannot continue | `compatibility::preview_isolation` |
| 23 | Local unavailable with no helper or a closed power gate | `compatibility::preview_isolation`, `a_local_call_on_an_unavailable_machine_is_refused_without_a_failed_job` |
| 24 | Intern idle and elapsed limits of 600 s and 900 s | `compatibility::preview_defaults` |
| 25 | Junior idle override of 2 s keeps the 3600 s elapsed cap | `compatibility::preview_defaults` |
| 26 | agy junior stays locked under a senior ceiling | `compatibility::preview_isolation` |
| 27 | Paid agy orchestrator drops low and warns | `compatibility::preview_defaults` |
| 28 | agy without an account model accepts low | `compatibility::preview_defaults` |
| 29 | OpenCode drops default effort silently | `compatibility::preview_defaults` |
| 30 | Copilot auto drops explicit effort without asking for a model override | `compatibility::preview_defaults` |
| 31 | Codex quota cap, cached window and reset | `compatibility::preview_role_with_quota`, `delegates_and_refuses_exhausted_quota` |
| 32 | Codex routing cannot enable the shell in a junior review | `compatibility::preview_isolation` |
| 33 | Codex approval override requires isolation | `compatibility::preview_isolation` |

### Resume and accounting

| Row | OpenCode behavior | Test |
| --- | --- | --- |
| 1 | Fresh call returns ok and a session ID. The job logs 13 input, 3 cached and 3 output tokens once. | `compatibility::opencode_resume` |
| 2 | Continue latest passes `--session ses_1` and records the same counts once for the new job. | `compatibility::opencode_resume` |
| 3 | Continue by job accepts the same account and refuses a rebound account directory. | `compatibility::opencode_resume` |

### Failure and timing fixtures only

| Row | Behavior | Test |
| --- | --- | --- |
| 1 | Three consecutive confirmation refusals stop Devin | `compatibility::devin_confirmations` |
| 2 | Progress resets the refusal count | `compatibility::devin_confirmations` |
| 3 | Devin quota error after a reply on exit zero yields limit_hit | `compatibility::devin_confirmations` |
| 4 | Silent OpenCode hits idle timeout | `compatibility::opencode_timeouts` |
| 5 | Periodic stderr resets idle until the elapsed cap | `compatibility::opencode_timeouts` |
| 6 | OpenCode nonzero exit fails after partial text and counts the step once | `compatibility::opencode_partial_failure` |
| 7 | agy init saves the ID before exit and the final reply reuses it | `compatibility::agy_early_session` |
| 8 | Blank agy reply fails and logs 9 input tokens once | `compatibility::agy_failures` |
| 9 | Embedded agy 429 yields limit_hit on exit zero | `compatibility::agy_failures` |
| 10 | Cursor usage limit after a partial result yields limit_hit | `compatibility::cursor_partial_limit` |
| 11 | Copilot reports the last stderr error | `compatibility::copilot_errors` |
| 12 | Copilot monthly exhaustion before work yields limit_hit and a reset hint | `compatibility::copilot_errors` |
| 13 | Copilot monthly exhaustion after edits saves the patch and stops at the limit | `compatibility::copilot_saved_work` |
| 14 | Interrupted Copilot logs 7 input tokens once | `compatibility::copilot_timeout` |
| 15 | Claude keeps the final result when the process lingers. The existing fake job uses a shortened grace period. | `claude.rs::a_result_ends_the_job_even_when_the_cli_lingers` |

## 6. Expected shell for senior calls

A senior call from `call_agent` or `roomia call` declares its shell use (#247). `expected_shell` (`--expected-shell`, repeatable) lists command prefixes with a trailing `*`, such as `cargo fmt*`. `shell_free` (`--shell-free`) gives a one-line reason for open investigation instead of a list. The job record keeps either one.

A senior call with neither runs as junior when the agent accepts junior. The reply and the dry run's `role_check` give the reason in `role_downgraded`. Cursor, Devin and agy cannot run as junior, so their call stays senior and `shell_undeclared` says no list was given. Intern and junior calls ignore the list. Plan dispatch, the garden and the worker are not affected, and neither is the leader's own session.

Where the adapter's output shows the commands the agent ran, Roomia compares each one with the list. A command outside it goes into the job's `shell_deviations`: at most 20 commands of up to 200 characters, and a count. Nothing is stopped or warned during the job. job_result and the job view show the field only when it has entries. An agent whose commands cannot be seen records nothing.

| Agent | Shell observable |
| --- | --- |
| codex | Yes. `codex.rs::parse` reads `command_execution` items from `exec --json`, and `expected_shell.rs::unwrap_shell` unwraps `bash -lc`. Not verified for private reviews. |
| claude | Yes. `claude.rs::parse` reads `tool_use` blocks named `Bash` from stream-json. Commands of native subagents are not verified. |
| agy | No. The stream holds `init`, text `step_update` events and the final result. Not verified for a senior run with tools. |
| opencode | No. The adapter sees `tool_use` events but does not read commands. Not verified whether they carry the command text. |
| copilot | No. The adapter sees `toolRequests` but does not read commands. Not verified whether they carry the command text. |
| cursor | No. The CLI returns one final JSON reply. |
| devin | No. The reply is plain text. Not verified whether the session export lists commands. |
| local | No. It runs as intern only, with no shell. |

## Leader test list

No rows require a live agent. All 75 checks use local policy, cached readings or fixture executables.
