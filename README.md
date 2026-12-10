<table>
  <tr>
    <td><img src="assets/icon.png" alt="roomia" width="96"></td>
    <td>
      <h1>roomia</h1>
      <b>Room of AI Coding Agents</b>
    </td>
  </tr>
</table>

Talk to one AI coding assistant and give it a team. Your leader splits the work into jobs, sends them to other coding CLIs and brings the results back for you to review.

## Multiple AIs, one CLI

Put the subscriptions you already pay for to work from one place. Claude Code, Codex, Copilot, Cursor, Devin, Gemini through Antigravity and free models through OpenCode can take jobs in the same room. You keep your own accounts, logins and provider limits. roomia invokes each tool's CLI without reading its credentials. Check usage with `roomia quota` and the effective thresholds with `roomia limits` where the provider's quota is available.

### Delegation

Start the leader with `roomia lead ACCOUNT`. Through MCP, it can split a goal into plan tasks and call a configured agent with the task, a role and pointers to the room notes. The leader can choose an account or let roomia route by task tier and available quota. To switch leaders, the outgoing leader writes a handoff. The next one picks up from the same board, minutes and running jobs.

Set a hard cap per account and quota window. roomia refuses a call that would reach the cap. An optional lower ask level pauses a leader's call for your approval in the desktop app. If you deny it or the request expires, the call is refused. A viewer reads and reports, a contributor can also edit files in its own copy, and an operator can also run shell commands such as builds and tests. Those roles apply to called agents. Writing jobs use isolated checkouts by default and go through the merge queue before landing.

## All your AIs, working together at the same time

One agent can fix tests while another updates the docs and you keep talking to the leader. In a supported Git workspace, each writing job gets its own worktree by default. roomia commits the job's changes separately, so you can inspect or revert them with Git. Use `git blame` to trace a line to its commit and match a job commit to the agent in the job record. The Project tab with per-line AI attribution is planned.

### Checks before merge

Enable the check gate to run configured tests in each job's checkout before it enters the merge queue. The queue checks the integration result and reuses a passing check when it can fast-forward to that exact commit. Only passing changes land. If the job conflicts or tests fail, roomia keeps its checkout for review or retry.

## Different AIs, same memory

A quick review and a long implementation both start with access to the same project context. A fresh job gets a focused prompt with pointers to the room and relevant notes. Any agent can use `roomia vault notes PATH` to find active notes attached to a file or folder, then follow links across the vault. The board and minutes carry the current work and decisions across sessions, providers and leader changes.

### Your repository's personal wiki

Follow the reasoning behind the diff. What does a change affect? What might it break? Why is that code there, and why does it take an unusual route? Jobs automatically leave a record of what happened. Agents file what the next person or agent would have trouble learning from the code alone: how things work, traps, decisions and open questions. Notes can point to the files they describe, and roomia can flag them as the code changes. You can keep your own notes alongside them.

The vault is a Git repository of plain Markdown with wikilinks. Open it in Obsidian or explore the graph, linked notes and backlinks in the desktop app's Memory tab. You can follow how a decision led to a change even while several agents are working on the project.

Status: early. The core works on Linux. The desktop app is being built and is not usable yet.

Tested on: Arch Linux with Hyprland, and about 90% of the testing has been done with Claude Code as the leader. Other leaders (Codex, Copilot, Cursor, Devin, Gemini) and other distributions should work, but they have had much less use, so expect rough edges and please report them. macOS and Windows are not supported yet.

## Install

See [INSTALL.md](INSTALL.md) for requirements, building the CLI and the app, and a first run.

## Why

Faster, because the work runs in parallel. Four jobs at once by default, each on the window of its own subscription. Tests go to one agent, docs to another, a review to a third, and the leader keeps working while they run.

Cleaner, because every job starts from nothing. A called agent gets a fresh session: the task, a pointer to the room's notes and nothing else. There is no long chat history to drag along, no side conversation, no old context competing for attention. It is the prompt every model would like to receive. That is also cheaper, since a short prompt on a new session costs far less than one more turn on a very long session.

Cheaper, because the right job goes to the right quota. Simple and well specified work goes to a free or small model. The hard parts go to the strong one. roomia shows every agent's quota and you decide how much of each window it may spend. Past the ask level you set, a leader's call waits up to a minute for your Approve or Deny in the Roomia app, and with no answer it is refused. It stops a call that would cross the cap you set, with no way to approve it.

Safer to trust, because someone checks. The leader reads each result, runs the tests and merges only what passed. A job that conflicts or fails its tests keeps its copy for you to look at.

Not tied to one session, because the state lives in plain files. Minutes, a board, deliverables, a cost log. Any agent starts by reading them, including a new leader after you switch.

Limits are respected, not dodged. roomia drives the official CLIs with your own logins. It does not call model APIs and it never reads your credentials.

## What a job looks like

You tell the leader: "the parser tests are flaky and the docs are out of date, fix both."

The leader splits it. A senior agent takes the tests. A free model takes the docs. Each one gets its own Git worktree, so they cannot step on each other. They work at the same time, and you can keep talking to the leader or check `roomia jobs`.

When a job ends, roomia commits its changes and queues the merge. The queue runs the project's tests and fast-forwards your branch only if they pass. The leader reads each result and tells you what happened, including what it did not trust.

## Agents

| Agent | How roomia drives it | Quota |
| --- | --- | --- |
| Claude Code | `claude -p`, one or several accounts | read from its logs and rate-limit events |
| Codex | `codex exec`, one or several accounts | read from its logs and rate-limit events |
| Antigravity (agy) | headless, one account | weekly quota on free or Plus, 5-hour per-family pools on paid plans, estimated between readings |
| Copilot | `copilot -p` | premium credits, or a ledger when it cannot read them |
| OpenCode | `opencode run`, including its free models | free-tier cooldowns and local stats |
| Cursor | `agent -p` | none shown, so it stays unknown and ranks last on a tie |
| Devin | `devin -p` | none shown, same as Cursor |
| Local model | llama.cpp on your machine | free |

`roomia route` and `roomia call auto` choose by task tier. Weights in `routing.toml` set the order and quota headroom breaks ties. An agent at or near a known limit is not picked. For OpenCode, agy and Devin, a reply that says the agent hit its usage limit counts as a limit and not as a failure, so an automatic call moves to the next one. Cursor does not do this yet.

Every `roomia call` and MCP `call_agent` specifies plan membership. Use `--plan PLAN_ID:TASK` on the CLI or `"plan": {"id": "PLAN_ID", "task": 1}` in MCP. The task number comes from the plan. A linked call updates the Plan card and Jobs tab and records the plan ID in the job's vault note. Use `roomia plan dispatch PLAN_ID` or MCP `plan_dispatch` to start ready tasks with their saved prompts.

For standalone work, use `--plan none --reason "standalone: investigate a separate report"` or send `"plan": "none", "reason": "standalone: investigate a separate report"` in MCP. The reason must start with `standalone: <why>`, `follow-up: <job id>` or `outside this goal: <goal name>`; several jobs sharing one goal belong in a plan with linked calls. Room status shows these reasons under `outside_plan_reasons`, keyed by job ID, even while a plan has open tasks.

## What else it does

- Isolated copies. In a Git workspace, a writing job gets its own worktree by default. Before the first one roomia shows how much disk a checkout takes. Set `worktrees = false` under `[workspace]` in `room.toml`, or pass `--worktree=false` for one call, to share the checkout instead. Without worktrees, calls lock the shared checkout.
- A merge queue that tests. A merge that conflicts or fails its tests keeps the job's worktree, and `roomia merge retry ID` tries again.
- A check gate, off until you set `enabled = true` under `[check]` in `room.toml`. When an agent finishes, roomia runs the `[tests]` commands for the files the job touched in the job's own checkout, outside the agent's sandbox. A failing command gets a second run, so one flaky failure does not count. If it fails twice, roomia resumes the same agent session with a short digest of the failures (test names and the first lines of each error) and checks again. The job is returned blocked, with the digest, when the agent cannot resume a session, when a round leaves exactly the same failures, after `max_resumes` rounds (default 2), or when the job runs past its token budget. A job that passes goes to the merge queue, which does not test the same commit again. `roomia check` runs the same check by hand and prints the digest.
- One leader, over MCP. `roomia mcp` serves tools with concurrent calls, so status and quota answer while a delegation runs. `roomia lead ACCOUNT` starts a leader attached to the room, and `roomia statusline` shows running jobs in Claude Code's status line.
- Visible limits. `roomia quota` shows one reading per account. `roomia cost` prints tokens per call, job or agent. `roomia limits` shows the per-account ask levels and caps for delegated calls.
- Roles for called agents (`intern`, `junior`, `senior`), a folder trust prompt, protected paths and a bubblewrap sandbox. See "Safety" below.
- Profiles. A profile is one file with every room setting except quota. `roomia init NAME` builds a room from it, and the room checks the profile before it starts. A profile can mark settings the leader may change, and each change is logged.
- A background worker that feeds approved backlog tasks to the local model while power and temperature allow.
- Plans. `roomia plan propose` splits a goal into tasks with separate paths so they can run together.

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
target/release/roomia --room ./room call auto "write unit tests for parse_header in src/header.rs" \
  --plan none --reason "standalone: standalone test coverage request"
```

```bash
target/release/roomia --room ./room backlog add "summarize today's minutes" --agent local --repeat
```

`--room` defaults to `./room`, or the nearest `.roomia` above the current folder. `roomia init` without `--room` creates `./.roomia` for the current folder. To use roomia from a leader CLI, register `roomia mcp --room <path>` as an MCP server there. `crates/NOTES.md` has the setup for each CLI and the details of every adapter.

## The room

A room is a folder:

```
room/
  minutes.md      what was said and decided, in order
  board.md        current goal and who is doing what
  deliverables/   what the agents produced
  backlog/        queued tasks for the worker
  costs.log       tokens and time per call
  sessions.json   one session id per agent
  room.toml       workspace, roles, protected paths, call and sandbox settings
  routing.toml    tiers, weights and per-agent settings
```

Workers don't listen in real time. Before a task they read the minutes and the board, do the work and leave the result in `deliverables/`. The leader reads it and moves on. The state lives in the room and not in the leader's head, so you can change leaders and the new one picks up from the files.

Calls keep context small: a short prompt that points at the notes, bounded status replies, an optional `max_context` with `on_max_context`, and per-call usage in `roomia cost`.

Headless jobs take the lowest free chair. Set `chairs` under `[room]` in `room.toml` to change capacity, or under an agent in `routing.toml` to cap that agent. A call waits in the queue if the room is full or its agent is busy. `roomia jobs` lists chairs and queued jobs, and `roomia job 3` shows the call in chair 3. `roomia agents --manual [agent]` prints the bundled cards that tell the leader what each agent is good at. Put what you learn about an agent in `~/.config/roomia/agents/<name>.md` and every room shows it.

## Leader continuity

`roomia lead ACCOUNT` opens an interactive session on any account that can lead: a Claude or Codex account, or the primary of opencode, copilot and agy. The leader can move between terminals and between model families without losing the thread, because it does not keep the thread in its own session. Before you switch, the outgoing leader writes a handoff to the room: open work, rules, messages, quota and the files in play. The next leader reads that first, then the board, the minutes and `room_status`, checks that each rule still holds and carries on. A handoff file lives in the room, so a Claude session, a Codex session and the next Claude account all start from the same place.

The same command can pick a session back up. `roomia lead claude --resume` continues the last session that account led, `--resume ID` names one, and `--fork` resumes a copy under a new id and leaves the original alone. Where the CLI has a session list, you can also choose from it.

## Room memory (the vault)

The vault is shared memory for the room: a small git repository of notes that every agent in the room reads and writes, one per room. It is also a way for you to follow a codebase through linked notes of your own. `roomia vault init` creates it (a plain `roomia init` already does) and `roomia vault init --no-instructions` skips touching your instruction files.

Its folders: `knowledge/` for how and traps, `decisions/` for decisions and rules, `open/` for issues, `log/` for the day-by-day record and job history, and `user/` for your free notes. Notes are anchored to the files they are about, and `roomia vault notes PATH` lists the active ones before you edit a file. Jobs write their facts automatically, and an agent adds a short note only when it learns something the next one cannot see in the code; a job that learns nothing leaves an empty draft, which is fine. `roomia note new TYPE "summary"` files one by hand. Anything you write in `user/` is yours. Notes are English only for now.

## Safety

The leader and the user are not restricted. Everything below applies to agents roomia calls.

Folder trust. `roomia init` asks whether to trust the workspace. Existing rooms start untrusted. Use `roomia trust PATH`, `roomia untrust PATH` or `roomia trust --list`. An untrusted folder gets safe defaults, and roomia ignores extra CLI args, wider sandbox or role settings and removed protections. `roomia agents` and MCP `room_status` list what was ignored.

Roles are separate from routing tiers:

| Role | What it can do | Default for |
| --- | --- | --- |
| `senior` | Edit, make local commits, change refs | Claude, Codex, agy |
| `junior` | Edit the workspace | OpenCode, Cursor, Devin |
| `intern` | Read the workspace and write deliverables; no shell, no Git writes, no session continuation | local |

Customize them under `[roles.NAME]` in `room.toml`. Per agent in `routing.toml`, set a fixed `role`, or `role = "auto"` with `default_role` and `max_role` so the leader can choose. A request above the ceiling needs a human to approve it. `[protect].paths` lists globs no called agent may change; `.env*` is protected by default.

What enforces this, and how strongly:

- Prevention with bubblewrap. Headless calls need it by default. It mounts protected paths, the room and routing configs and the approvals state read-only, makes Git metadata read-only for roles that cannot commit, and gives interns a read-only workspace with writable `deliverables/`. Paid CLIs keep their own permission system. Network stays on, because the models are remote.
- Prevention with Git hooks. Calls set `core.hooksPath` so `pre-commit`, `pre-rebase` and `pre-push` check the role. `--no-verify` bypasses hooks, and these replace project hooks for the call.
- Detection. roomia compares HEAD, refs and protected file hashes before and after each call. A violation fails the job and shows the Git commands to review before undoing. Nothing is reverted for you.

`[sandbox] home` in `room.toml` is `hide-secrets` (default; hides SSH, GPG, cloud and CLI credential folders), `private` or `real`. `backlog add` approves the exact task text, and a task edited by hand must be approved again. This is a guard against mistakes and prompt injection from a model, not a security boundary against a hostile program running as you.

## More than one account

If you have more than one account of a service, say a work and a personal Claude login, roomia can run each as its own agent. `roomia account add claude` makes `claude2`. It creates a private config directory, asks how to sign in and registers the name. Then `roomia call claude2 "task" --plan none --reason "standalone: separate request"` runs on that account. `codex` works the same way. Only the child process sees the account, and roomia does not read the CLIs' own credential files.

By default a retry never moves to another account of the same service. Setting `failover = true` under `[accounts]` in `room.toml` allows it and shows a warning about provider terms. Use only accounts you own, and read your provider's terms. Only one agy instance is allowed: Google's Antigravity terms prohibit pooling entitlements.

## Benchmarks

A small suite compared agents on tasks with a hidden check. The results are narrow: the tasks were well specified puzzles. In it a free DeepSeek model through OpenCode passed every well-specified task, about 1.5 to 3 times slower than the paid CLIs. It says nothing yet about vague specs or long sessions. Results are in `bench/RESULTS.md`.

## Plans

- The desktop app: the leader's terminal in the middle, the rooms on one side, the queue, quota and chairs a glance away. A prototype is in `spikes/gpui-term`.
- Windows once Linux is solid.

Platform-specific code lives behind `crates/roomia-core/src/platform/`.

## Notes

- `crates/NOTES.md` has setup and adapter details. `REFERENCES.md` lists the projects this learned from.
- Linux only for now. Bubblewrap and systemd are optional but recommended.
