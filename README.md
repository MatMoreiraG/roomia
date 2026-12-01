# roomia

Put the AI coding CLIs you already pay for in the same room and let one of them run the show.

I have Claude Code, Codex and Gemini (`agy`) on cheap plans, plus free models through OpenCode and a small model
on my laptop GPU. Each one runs out at a different time and each is good at different things. roomia lets me
talk to one of them (the leader, any of them) and have it hand work to the others, with everyone reading the same
notes so nobody needs the whole story re-explained.

The bet: three US$ 20 plans, free models and a local model, used together, should do about as much as one
US$ 100 plan. If it can't get there, it isn't worth much.

Status: early. The core works as a CLI and an MCP server on Linux. The desktop app (GPUI) is still a prototype in
`spikes/gpui-term`.

## What works today

- Headless calls to `claude`, `codex`, `agy`, `opencode`, `copilot` and a local llama.cpp model. Calls start fresh by
  default. Use `--continue` to resume.
- Quota reading: Codex and Claude from their own logs and rate-limit events, Gemini as an estimated range until
  a real number shows up (a 429 means 100%).
- Routing: `roomia route` picks an agent from the task, a junior/senior hint, what each agent is good at
  (`room/routing.toml`) and how much weekly quota is left per remaining day.
- MCP server (`roomia mcp`) with concurrent tool calls, so status and quota queries can finish during a delegation.
- A background queue (`roomia worker`) that feeds approved tasks to the local model while power and temperature allow it.
- Role-based permissions, workspace trust and bubblewrap protection for headless calls on Linux.

## Try it

```bash
cargo build --release
```

```bash
target/release/roomia --room ./room init
```

```bash
target/release/roomia --room ./room quota
```

```bash
target/release/roomia --room ./room call auto "write unit tests for parse_header in src/header.rs"
```

```bash
target/release/roomia --room ./room backlog add "summarize today's minutes" --agent local --repeat
```

To use it from a leader CLI, register `roomia mcp --room <path>` as an MCP server in that CLI.
`crates/NOTES.md` has the setup for each one and the details of every adapter.

## How it works

A room is a folder:

```
room/
  minutes.md      what was said and decided, in order
  board.md        current goal and who is doing what
  deliverables/   what the agents produced
  backlog/        queued tasks for the worker
  costs.log       tokens and time per call
  sessions.json   one session id per agent
  room.toml       workspace, roles and protected paths
  routing.toml    routing tiers and per-agent role assignments
```

Workers don't listen in real time. Before a task they read the minutes and the board, do the work, and leave the
result in `deliverables/`. The leader reads it and moves on. Since everything lives in the room and not in the
leader's head, you can switch leaders when one runs out of quota and the new one just reads the room.

Headless calls lock the workspace across rooms. Senior roles share the lock by default and other roles take it
exclusively. Shared calls can report overlapping changes. `roomia open` prints a command to resume a session
interactively as the leader, outside the headless locks and role controls.

### Folder trust and roles

`roomia init` asks whether to trust the workspace when stdin is a terminal. Existing rooms start untrusted.
Use `roomia trust PATH`, `roomia untrust PATH` or `roomia trust --list`. Trust follows the canonical workspace
path and lives in `$XDG_STATE_HOME/roomia/trusted.json` (default `~/.local/state/roomia/trusted.json`).
Untrusted folders get safe defaults. Roomia ignores extra CLI args, wider sandbox or role settings, removal
of default protections, shared locks for juniors and backlog verification. `roomia agents` and MCP
`room_status` list ignored settings and effective roles.

The leader and user are unrestricted. Roles for called agents are independent of routing tiers.

| Role | Shipped permissions | Default assignment |
| --- | --- | --- |
| `senior` | Edit and make local commits or change refs | Claude, Codex, agy |
| `junior` | Edit the workspace | OpenCode |
| `intern` | Read the workspace and write deliverables, with shell, Git writes and session continuation disabled | Local |

`room.toml` has commented defaults for each preset, including limits. Customize a role under `[roles.NAME]`,
add a role, or disable a preset with `enabled = false`. Assign a fixed `role` in `routing.toml` or use
`role = "auto"` with `default_role` and `max_role` (which defaults to `default_role`). Pass `--role junior`
or MCP `call_agent {role: "junior"}` to select a role. A request above the ceiling needs human approval.
Answer the MCP form when your client offers one, or run `roomia approve-role ID` and retry the call.
Roomia saves the decision for that room, workspace, agent and role. `lock_role = true` permits only the
default role. An explicit `roles = ["intern", "junior"]` list locks the agent to those roles. Locks apply
in untrusted folders and take precedence over prior approvals. Calls report the role used in the reply,
job records, cost reports and status line.

`[protect].paths` lists workspace-relative globs shared by all called roles. The default protects
`.env*` at any depth. A trusted workspace can set its own paths. Role-specific `protected_paths` add
protection. `dependencies = false` also protects common dependency manifests and lockfiles.

### Prevention and detection

- **Bubblewrap prevention.** Headless calls require bubblewrap by default. It mounts existing protected
  paths, room and routing configs, and external approval state read-only. Roles without `commit` get
  read-only Git metadata, including linked worktree metadata. Interns get a read-only workspace with
  writable `deliverables/` mounts. OpenCode and local also get a read-only host and private temp and process
  filesystems. Paid adapters retain their native CLI permissions and writable provider state.
- **Git hook prevention.** Every headless call sets `core.hooksPath` through environment overrides.
  Roomia's `pre-commit`, `pre-rebase` and `pre-push` hooks check the role’s allowed actions.
  Git's `--no-verify` bypasses hooks where Git supports that flag. The hooks replace project hooks for the call.
- **Detection.** Roomia compares HEAD, refs and protected file hashes at call boundaries. Violations
  fail the job, populate `violation` and show Git commands for review before undoing. Changes remain
  in place. Concurrent local activity can affect attribution. Push detection uses local remote-tracking refs.
  A push that leaves them unchanged can go undetected, and a fetch that moves them can trigger a violation.

Trusted rooms can set `sandbox = "best-effort"` or `"off"` per agent. An unwrapped call relies on
provider permissions, hooks and detection. Deliverables-only, read-only and network-off roles still
require bubblewrap. `[sandbox] home = "hide-secrets"` masks common credential paths by default, including
SSH and GitHub CLI paths. `"private"` mounts an empty home with the provider’s state restored.
`"real"` leaves the ordinary home visible. Role network access defaults to on so providers can connect.

`backlog add` approves the exact task contents. For a hand-added or edited file, use `backlog approve FILE`
or MCP `backlog_approve {file: "FILE"}` with a client that supports elicitation. Approvals live outside the
room and workspace. The worker only runs a verify command for an approved file in a trusted workspace,
using the worker's own permissions.

### Extra accounts

`roomia account add claude` creates an isolated config directory (mode 0700), runs that CLI's login with only
`CLAUDE_CONFIG_DIR` (or `CODEX_HOME`) set for the child process, and registers `claude2`, so a Claude leader can call
`roomia call claude2 "task"` on another subscription. `account list|login|remove|link` manage them. roomia never reads
the CLI's credential files. `account add` asks how to sign in: browser login, a Claude subscription token
(`claude setup-token`) or an API key. A token or key is typed hidden and kept in a 0600 file inside the account's
directory (never in accounts.json, jobs or logs) and is passed only to that account's child process; the sandbox hides the folder.
It edits no shell rc, and refuses `~/.claude` and `~/.codex`. Use accounts you own: only one agy
instance is allowed, because Google's terms prohibit pooling. Quota and routing still treat an account as its base
agent for now; calls to an account are explicit.

## Benchmarks

`bench/` holds a small suite I use to check the "US$ 60 vs US$ 100" claim. So far the surprise is that a free
DeepSeek model passed every well-specified task, including the hard set. Where paid models still win is speed and
vaguer work. Results in `bench/RESULTS.md`.

## Plans

1. Core on Linux (in progress).
2. The GPUI app: the leader's terminal, the other agents a click away, a live output panel, quota at a glance.
3. Make it usable by someone who isn't me: guided first launch, one-click local model.
4. Windows once Linux is solid. macOS if someone sends a PR.

Platform-specific code lives behind `crates/roomia-core/src/platform/` so this doesn't need a rewrite later.

## Notes

Design notes and measurements from the early experiments are in `spikes/`. Related projects are listed in
`REFERENCES.md`.

License: GPL-3.0.
