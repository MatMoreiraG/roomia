# roomia

Your subscriptions, working together.

roomia lets the AI coding CLIs you already pay for work on your project at the same time. You talk to one
leader, say Claude Code. It hands jobs to the other agents you have (Codex, Gemini through agy, Copilot,
Cursor, Cursor, Devin, OpenCode's free models, a local llama.cpp model), several at once, each in its own copy of the project. The
results come back to the leader, which checks them and tells you what happened. It is for people who have
more than one of these tools and are tired of using them one at a time.

The name is room + IA (Portuguese for AI).

Status: early. The core works on Linux. The desktop app is only a prototype in `spikes/gpui-term`.

## Before and after

Without roomia: you work in one agent until its 5-hour window runs out. Then you open another terminal with
another agent, ask it to re-read the project, find where you stopped and carry on. One agent after the other,
while the windows of the others sit idle. If you want two of them working at once, you split folders, decide
who does what and merge by hand.

With roomia: you talk to one leader. It gives the tests to Codex, the docs to a free model and a review to
Copilot, up to four jobs at once, while it keeps working itself. Each agent uses its own subscription's window,
so the work runs in parallel instead of in a queue. The windows you already pay for get used instead of
waiting, and you keep one conversation instead of five terminals.

Limits are respected, not dodged. roomia shows each agent's quota, and you decide how much of each window it
may spend.

## What it does

- Parallel jobs. A call can run in the background in one of the room's chairs (four by default). The leader
  starts several and keeps going; `roomia job wait ID` blocks on one. Each job has an idle timeout and a hard
  cap per agent, and a job that times out keeps its session so you can resume it.
- Isolated copies. In a Git workspace, a writing job gets its own Git worktree and object store by default.
  Before the first one, roomia shows how much disk a checkout takes. When the job finishes, roomia checks
  it did not tamper with Git, commits its changes, and queues the merge. The queue tests the result and
  fast-forwards your branch. A merge that conflicts or fails its tests keeps the job's worktree. Set
  `worktrees = false` under `[workspace]` in `room.toml` (or pass `--worktree=false` for one call) to
  share the checkout instead. Without worktrees, calls lock the shared checkout:
  senior roles share the lock by default, other roles take it exclusively, and shared calls can report
  overlapping changes.
- One leader. roomia runs as an MCP server (`roomia mcp`) with concurrent tool calls, so status and quota
  queries answer while a delegation runs. `roomia lead ACCOUNT` starts a leader attached to the room, and
  `roomia statusline` shows running jobs in Claude Code's status line.
- Visible limits. Codex and Claude read quota from their logs and rate-limit events. agy shows its weekly quota
  remaining and estimates it between readings. Copilot reads its premium credits, or keeps a ledger when it
  cannot. OpenCode tracks free-tier cooldowns and estimates usage from local stats. Cursor and Devin show no
  balance, so their quota stays unknown and they rank last on a tie. `roomia quota` shows one
  reading per account; `roomia cost` prints tokens per call, job or agent. Per-window limits are being built:
  for each account you set an `ask` level, where roomia asks you before spending more, and a `cap` it never
  crosses. A call that would pass the cap is refused or stopped.
- A room of plain files: minutes, a board, deliverables, a backlog, a cost log and the session ids. Every agent,
  including a new leader, starts by reading it.
- Headless calls to each agent, with a fresh session per call by default and `--continue` to resume one.
- Roles for called agents (`intern`, `junior`, `senior`), a folder trust prompt, protected paths and a
  bubblewrap sandbox. See "Safety" below for what each layer does and does not do.
- A background worker that feeds approved backlog tasks to the local model while power and temperature allow.
- Picking the agent for a task. `roomia route` and `call auto` choose by task tier, with weights in
  `routing.toml` setting the order and quota headroom breaking ties. Agents near or at a known limit are not
  picked. If OpenCode refuses a call before work starts because of its free limit, an automatic call goes to
  the next eligible agent.

roomia does not call model APIs and never handles your credentials. It drives the official CLIs (`claude`,
`codex`, `agy`, `opencode`, `copilot`, Cursor's `agent`, `devin`, a local llama.cpp model) the way you would from a terminal, with your own
login.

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

`--room` defaults to `./room`, or the nearest `.roomia` above the current folder; `roomia init` without
`--room` creates `./.roomia` for the current folder. To use roomia from a leader CLI, register
`roomia mcp --room <path>` as an MCP server there. `crates/NOTES.md` has the setup for each CLI and the details
of every adapter.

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

Workers don't listen in real time. Before a task they read the minutes and the board, do the work and leave the
result in `deliverables/`. The leader reads it and moves on. The state lives in the room and not in the leader's
head, so you can also change leaders and the new one picks up from the files.

Calls keep context cheap: a short prompt that points at the notes, bounded status replies, an optional
`max_context` with `on_max_context`, and per-call usage in `roomia cost`.

Headless jobs take the lowest free chair. Set `chairs` under `[room]` in `room.toml` to change capacity, or
under an agent such as `[local]` in `routing.toml` to cap that agent. A `[chairs]` table in
`~/.config/roomia/config.toml` caps an agent across all rooms. A call waits in the queue if the room is full or
its agent is busy.

`roomia jobs` lists chairs and queued jobs. Use `roomia job 3` for the running call in chair 3,
`roomia job 3F` for its latest finished call, or `roomia job 3X` for a failure or cancellation.
When the chair fills again, use the job ID to retrieve the earlier result. `roomia jobs --json` gives
scripts the job ID and the chair number. The status line shows the agent's icon with `#3`, `#3F`, `#3X`,
or `Q` for a queued call; a failed call shows its run time and how long ago it failed, as in `41s (5s)`.
Jobs of another room carry its project name, as in `webshop#1`.

`roomia open` prints a command to resume a session by hand as the leader, outside the locks and the role
controls.

Use `roomia agents --manual [agent]` or the MCP `agent_manual` tool to read the bundled cards. Instances
inherit their adapter's card. Put what you learn about an agent in `~/.config/roomia/agents/<name>.md`
(or `$XDG_CONFIG_HOME/roomia/agents/<name>.md`): every room shows it. Notes that only matter for one
project go in `agents/<name>.md` inside that room.

## Safety

The leader and the user are not restricted. Everything below applies to agents roomia calls.

Folder trust. `roomia init` asks whether to trust the workspace. Existing rooms start untrusted. Use
`roomia trust PATH`, `roomia untrust PATH` or `roomia trust --list`; trust lives in
`$XDG_STATE_HOME/roomia/trusted.json`. An untrusted folder gets safe defaults and roomia ignores extra CLI
args, wider sandbox or role settings, removed protections, shared locks for juniors and backlog verification.
`roomia agents` and MCP `room_status` list what was ignored.

Roles are separate from routing tiers:

| Role | What it can do | Default for |
| --- | --- | --- |
| `senior` | Edit, make local commits, change refs | Claude, Codex, agy |
| `junior` | Edit the workspace | OpenCode |
| `intern` | Read the workspace and write deliverables; no shell, no Git writes, no session continuation | local |

Customize them under `[roles.NAME]` in `room.toml`. Per agent in `routing.toml`, set a fixed `role`, or
`role = "auto"` with `default_role` and `max_role` so the leader can choose with `--role` or MCP
`call_agent {role}`. A request above the ceiling needs a human to approve it (an MCP form, or
`roomia approve-role ID`). `lock_role = true` or `roles = [...]` locks an agent to specific roles, even in
untrusted folders. `[protect].paths` lists globs no called agent may change; `.env*` is protected by default.

What enforces this, and how strongly:

- Prevention with bubblewrap. Headless calls need it by default. It mounts protected paths, the room and routing
  configs and the approvals state read-only, makes Git metadata read-only for roles that cannot commit, and gives
  interns a read-only workspace with writable `deliverables/`. OpenCode and the local model also get a read-only
  host and private temp and process filesystems. Paid CLIs keep their own permission system and their own
  writable state. Network stays on, because the models are remote.
- Prevention with Git hooks. Calls set `core.hooksPath` so `pre-commit`, `pre-rebase` and `pre-push` check the
  role. `--no-verify` bypasses hooks, and these replace project hooks for the call.
- Detection. roomia compares HEAD, refs and protected file hashes before and after each call. A violation fails
  the job, fills `violation` and shows the Git commands to review before undoing. Nothing is reverted for you.
  Push detection looks at local remote-tracking refs, so a push that leaves them unchanged can go unnoticed.

`[sandbox] home` in `room.toml` is `hide-secrets` (default; hides SSH, GPG, cloud and CLI credential folders),
`private` (empty home plus the provider's own state) or `real`. A trusted room can set `sandbox = "best-effort"`
or `"off"` per agent; roles that need isolation still require bubblewrap.

`backlog add` approves the exact task text. Edit a task by hand and you must approve it again with
`roomia backlog approve FILE`. Approvals live outside the room. The worker runs a task's `verify` command only
for an approved file in a trusted workspace, with the worker's own permissions.

This is a guard against mistakes and prompt injection from a model, not a security boundary against a hostile
program running as you.

## More than one account

If you have more than one account of a service yourself, say a work and a personal Claude login, roomia can
run each as its own agent. `roomia account add claude` makes `claude2`. It creates a private config directory
(mode 0700), asks how to sign in (the CLI's own browser login, an API key, or for Claude only a subscription
token from `claude setup-token`; codex uses login or key) and registers the name. Then
`roomia call claude2 "task"` runs on that account. `codex` works the same way. Run the command from an
initialized room to add the instance to its `routing.toml`. Use `roomia account link claude2` to make that
login available in another room.

Only the child process sees the account: roomia sets `CLAUDE_CONFIG_DIR` or `CODEX_HOME` and, for a token or
key, the matching variable, and removes variables it inherited that could pick the wrong account. A token or key
is typed hidden and kept in a 0600 file inside the account directory. It never goes into `accounts.json`, job
records or logs. roomia does not read the CLIs' own credential files and refuses `~/.claude` and `~/.codex` as
account directories. New Claude accounts start with a permission profile for headless work (edit, build and test
tools, local git; no sudo, no push). It denies `curl` and `wget`, but `npm`, `python3` and `cargo` can still
reach the network, so it is not a network block.

Instances have their own job records, session histories and routing settings. An instance table such as
`[claude-review]` with `adapter = "claude"` and its own model or role shares the default Claude account.
Add a separate `config_dir` for a separate login. `roomia quota` lists the agents that share each account.
By default, a retry never moves to another account of the same service. Setting `failover = true` under
`[accounts]` in `room.toml` allows it and displays a warning about provider terms.

Use only accounts you own, and read your provider's terms. Only one agy instance is allowed: Google's
Antigravity terms prohibit pooling entitlements and its staff say orchestrating several Pro accounts is a
violation that can suspend the accounts.

## Benchmarks

`bench/` has a small suite that compares agents on tasks with a hidden check. The results are narrow: tasks were
well specified puzzles, and the first round had a check an agent could see. In it a free DeepSeek model through
OpenCode passed every well-specified task, about 1.5 to 3 times slower than the paid CLIs. It says nothing yet about
vague specs, long sessions or how much a bigger plan is worth. Results are in `bench/RESULTS.md`.

## Plans

- Finish the `ask` and `cap` limits per account and window.
- The GPUI app: the leader's terminal, the other agents a click away, a live output panel.
- Windows once Linux is solid.

Platform-specific code lives behind `crates/roomia-core/src/platform/`.

## Notes

- `crates/NOTES.md` has setup and adapter details. `REFERENCES.md` lists the projects this learned from.
- Linux only for now. Bubblewrap and systemd are optional but recommended.
