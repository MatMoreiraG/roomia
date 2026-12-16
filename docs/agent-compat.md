# Agent compatibility

## 1. The standard for delegated calls

I, J and S mean intern, junior and senior. Parentheses give the default ceiling before room settings or approval.

| Agent | Roles and shell | Effort | Model and Free plan | Errors and silence | Resume | Usage and cost | Quota source |
| --- | --- | --- | --- | --- | --- | --- | --- |
| Standard | Only S may have a shell. Refuse unsafe roles. | Omit an unsupported setting and tell the caller. | Use the request, account default, then CLI default. Check known limits before launch. | Name the cause and a safe retry. Reject blank replies. Distinguish idle from elapsed time. | Save the ID early. Resume only on the same account with permission. | Count each turn once, including measurable failures. | Report the window, reset and freshness. Mark estimates and unknowns. |
| codex | I J S (S), shell feature off below S | Reasoning config, catalog levels | Cached list. Free excludes ultrafast. | Failed turn or rollout error. Private review suppresses raw output. | `exec resume ID` | Cumulative totals, per-call difference and rollout fallback | Session events or app-server, 5 h and weekly |
| claude | I J S (S), deny Bash and Monitor below S | `--effort` | CLI default. Free excludes Fable. | Failed result or rejected 5 h window. Final result gets 30 s exit grace. | `--resume ID` | Result or distinct messages, including cache writes and reads | Rate events and status line, 5 h and weekly. Refresh can spend. |
| agy | I S (I), inline input for I, sandbox for S | Suffix wins. Some models take [`--effort`](https://antigravity.google/docs/cheatsheet/). | Free includes hydrogen, excludes neon and carbon | Streamed steps, final result, 429 or empty reply | `--conversation ID` | Final input, cache reads and output | `/usage` by family, 5 h and weekly. Fallback probe can spend. |
| opencode | I J S (J), deny shell and use `/bin/false` below S | Select `#variant` in the model | First available account row, else [CLI default](https://opencode.ai/docs/cli/commands). Zen free list or another provider. | Error event, free cooldown or provider balance | `--session ID` | Sum finished steps, including cache and reasoning | Provider status or free-limit history and local stats estimate |
| copilot | I J S (J), deny shell below S | Explicit non-auto model only. Max maps to xhigh. | Free uses `auto` | Model error, last stderr error or monthly credits spent | `--resume ID` | New session records, premium requests and AI credits | Monthly GitHub counter or ledger estimate |
| cursor | S (S), ask mode for reading | Model ID only | CLI defaults to auto. Roomia Free allows composer-2.5 and refuses explicit auto. | Error result or usage limit. One final JSON reply. | `--resume ID` | Result including cache reads and writes | `agent usage`, remaining converted to used, 10 min cache |
| devin | S (S), normal for reading | Model ID only | Listed IDs. Free accepts `swe-2-flash` and `swe-2-flash-medium`. | Stop after three confirmation refusals. Check quota errors even on exit zero. | `--resume ID` | Session export and final metrics | Interactive `/usage`, daily and weekly, 5 min cache |
| local | I (I), OpenCode shell restrictions | None | Defaults to `local/local` | Check server and power. Stop on lost availability. | I cannot resume | OpenCode step counts | No provider quota |

## 2. What works now

- `read_only: true` removes writes. Even private Linux [Codex reviews](https://developers.openai.com/codex/cli/reference/) keep the shell off below senior. [Claude](https://code.claude.com/docs/en/cli-reference), [OpenCode](https://opencode.ai/docs/permissions/) and [Copilot](https://docs.github.com/en/copilot/reference/copilot-cli-reference/cli-command-reference) restrict tools. Cursor trust and force, Copilot blanket approval, Claude's Cargo allowlist and Devin dangerous mode require enforced isolation. Devin uses smart mode for other writes.
- CLI and MCP warn when they drop explicit effort. OpenCode keeps the chosen model and variant. Unsupported defaults and presets disappear quietly. Typos, disallowed catalog levels and role violations still fail. Changing account defaults needs `model_reason`. Room lists outrank caches. Unknown models pass the plan check (`plans.rs`).
- Either output pipe or watched file activity resets idle time (default 600 s). Wall time stays capped at 900 s for intern and 3600 s otherwise. Only Claude can finish before exit. [agy streaming](https://antigravity.google/docs/cli/headless/) reports progress and the session ID early.
- Intern starts fresh. Junior and senior can continue by job or latest session. On measured context overflow, Codex and supported Claude versions can compact. Otherwise Roomia starts fresh with a summary when available. Cursor and Devin resume headlessly only.
- `adapter.rs::provider_refusal` distinguishes provider errors from Roomia caps. A refusal before work means `limit_hit`. After workspace edits, `stopped_at_limit` preserves work. Live share checks cover Codex, Claude and externally refreshed agy readings.

## 3. What stays different

### Could improve later

- Validate effort inside model IDs and suggest a model from the account's catalog. Check actual plan data where available. If every OpenCode row is unavailable, a named call still tries row one. Offer a dry-run warning before that attempt.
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
