<table>
  <tr>
    <td><img src="assets/icon.png" alt="roomia" width="96"></td>
    <td>
      <h1>roomia</h1>
      <b>Room of AI Coding Agents</b>
    </td>
  </tr>
</table>

Put your coding agents in one room. Claude Code, Codex, Copilot, OpenCode, Antigravity, Cursor, Devin and a model on your own machine share one project. One of them leads. The others take the jobs.

You talk to the leader the way you already talk to your coding CLI. When there is work to hand out, it splits the work into jobs and sends each job to another agent, running on a plan you already pay for or on a free one. Each job edits its own copy of the repository, gets tested and waits in a queue before it lands. Everything they learn goes into one shared set of notes that every agent, and you, can read.

This README is the long version. It explains how each part works, what is built and what is still planned.

## Multiple AIs, one CLI

You talk to one leader. It hands work to the plans you already pay for, and you can swap the leader mid-project without losing the thread.

### How delegation works

1. Start a leader with `roomia lead ACCOUNT`, for example `roomia lead claude`. Any account that can lead works: a Claude or Codex account, or the primary account of OpenCode, Copilot, agy or Devin. The leader is your normal CLI session with roomia attached as an MCP server (`roomia mcp`). A Devin leader waits for mail with the blocking `awaitmail` (or `roomia mail await` in the foreground), because a background shell finishing does not start a new turn in Devin. An OpenCode leader gets a private server of its own, see [How mail wakes an OpenCode leader](#how-mail-wakes-an-opencode-leader).
2. The leader starts by reading the room: `room_status`, the board, the minutes and a handoff if the last leader left one.
3. For a goal with several parts, the leader proposes a plan (`roomia plan propose`). A plan is a list of tasks with separate file paths, so the tasks can run at the same time without touching each other.
4. For each task the leader reads the agent's card (`agent_manual`), checks quota and calls the agent with `call_agent`. Every call carries the task, a model, an effort, an estimate, and a reason. A junior or senior call must also declare the files it may edit, move or only read (MCP `access`, CLI `--edit`, `--move`, `--read`), or it is refused before any spend; intern calls need none. A call that belongs to a plan can link it (`"plan": {"id": "PLAN_ID", "task": 1}`); the link is optional. `plan_dispatch` starts every ready task of a plan with its saved prompt.
5. The leader can name the account, or ask roomia to pick one with `roomia call auto` (`roomia route` shows the choice). The `light`, `medium`, and `heavy` routing tiers in `routing.toml` describe task difficulty. Roomia infers light or heavy from the task text. Use `--tier medium` to request medium explicitly. Weights set the order, quota headroom breaks ties, and an agent at or near a known limit is skipped.
6. The call returns at once. The job runs in the background in a free chair, and the leader keeps working or keeps talking to you. When the job ends, the leader reads the result, runs the checks it trusts and tells you what happened.

roomia drives each tool through its official CLI (`claude -p`, `codex exec`, `copilot -p`, `opencode run`, `agent -p`, `devin -p`) with your own login. It does not call model APIs and it does not read the CLIs' credential files.

### How mail wakes an OpenCode leader

When a job ends, its mail has to start a new turn in the leader. For an OpenCode leader roomia starts one private `opencode serve` on a free loopback port and connects the OpenCode TUI to it. The desktop app then posts a short "mail is waiting" message to that leader's own session. A wake starts a turn in the leader, so it uses its model like any other prompt; opening the leader does not.

- The server has a random password. It stays in memory and in the environment of the server, the TUI and `roomia lead`. roomia never writes it to disk, a log, the command line or the leader's record, and never reads OpenCode's stored logins.
- A new leader gets a session id that roomia picks, and a resumed one keeps its id. roomia never guesses the newest session.
- The server ends with the leader: when you close or switch it, when it exits, and also when the app or `roomia lead` dies.
- The pane shows `wake pending` until the session is known, and `wake failed` with the reason when a wake could not be delivered.
- If the server cannot start, OpenCode starts as before and the pane shows `wake unavailable` with the reason. The same happens when you pass OpenCode's own `--continue`, `--server` or `--standalone`, since roomia then does not know the session or the server. Use `roomia lead opencode --resume ID` to continue a session.

The automatic wake needs the desktop app. In a plain terminal the leader still waits with `roomia mail await`. This was checked with OpenCode 2.5.0; `curl` has to be installed.

### Your credits, your call

The first question everyone asks is whether this eats their credits. You decide how much each account may spend.

Every account has two quota windows where the provider has them: 5 hours and weekly. For each one you set a cap in percent:

```bash
roomia limits set claude --five-hour 60 --weekly 80 --five-hour-ask 40 --weekly-ask 60
```

- The cap is a hard stop. If the account's reading is at or past the cap, roomia refuses the call. There is no button to approve it anyway.
- The ask level is optional and sits below the cap. Past it, a leader's call waits for you to approve or deny it. You answer in the leader's own terminal when its CLI can show the question, in the desktop app, or with `roomia approvals answer ID approve` (or `deny`) in another terminal. The wait is 60 seconds and is fixed on purpose. A denial or no answer refuses the call.
- To decide ahead of time, run `roomia approvals policy ACCOUNT KIND allow` (or `deny`) in your own terminal. It sets a standing answer for one account and one kind of question: `quota-ask`, `role`, `effort`, `caps`, `call-default` or `conversation-limit`. `ask` brings the question back. The old `approvals.*` settings that could let an unanswered call through are gone, and roomia ignores them.
- `roomia quota` shows one reading per account, `roomia limits` shows the caps and ask levels in force, and `roomia cost` prints tokens per call, job or agent.
- `roomia limits set ACCOUNT ... --room --until DATETIME` writes a cap for one room only, with an expiry.

The 5-hour check decides whether a task starts. A job already running may end a little above it.

Each role also has a token budget per call. Tokens are counted as new input plus output, with cache reads at a tenth, because cache reads are most of what agents report and cost little.

| Role | Warning at | Hard stop at | Time limit | Highest effort |
| --- | --- | --- | --- | --- |
| `intern` | 120,000 | 360,000 | 15 min | medium |
| `junior` | 300,000 | 3,000,000 | 60 min | max |
| `senior` | 300,000 | 3,000,000 | 60 min | max |

A job that hits the hard stop is stopped and its work is saved, and the leader decides whether to continue it, hand it to another agent or leave it partial.
The hard stop is enforced while a job runs only for agents whose CLIs report tokens live: Claude, Codex and OpenCode. For agy, Copilot, Cursor and Devin, the role's time limit is what bounds a job.

### Roles: what a called agent may touch

The second question is whether a cheap model gets to run commands on your machine. Every agent roomia calls gets one of three roles, lowest first:

- `intern` reads the workspace and writes its own report under `deliverables/`. It edits nothing else and has no shell.
- `junior` can also edit files in its own disposable copy of the repository. It has no shell, so it runs no tests. The merge queue runs them.
- `senior` is a junior with a shell. It builds and tests inside its copy.

No called role commits, pushes or lands anything. roomia commits the job's diff, and the merge queue tests it and lands it. The leader reviews a job first only when it left what it declared: see [Tested before it lands](#tested-before-it-lands).

Each agent has one setting, its highest role (`role` in `routing.toml`). The defaults:

| Agent | Highest role by default |
| --- | --- |
| Claude Code, Codex, OpenCode, Copilot | `junior` |
| Cursor, Devin | `junior`, but their CLIs cannot turn the shell off in a headless call, so every call asks for approval until you set `role = "senior"` (or `max_role`) in `routing.toml` |
| Local model | `intern` |
| agy | `intern`; `senior` runs tools headless with `--dangerously-skip-permissions`, only inside the sandbox, and `junior` is refused |

A call can ask for a role above the agent's highest one. That call waits for your approval, asked and answered the same way as at the quota ask level, with the same 60 seconds and the same standing policies. roomia never quietly picks a lower role or another agent instead.

`[roles] senior = false` in `room.toml` turns the senior role off for every agent in the room. It is on by default on Linux (bubblewrap), where roomia's sandbox is tested end to end, and off elsewhere. On Windows and macOS, `[roles] senior = true` runs it inside [roomwrap](https://github.com/MatMoreiraG/roomwrap); roomwrap must sit next to roomia (the installer puts it there); roomia never takes it from PATH, where an agent's writable folder could hold another one. On macOS it is also found in Homebrew's and the system's program folders. It stays off by default there until roomwrap's end-to-end test runs in CI. Only you change it. The leader can't.

The leader itself is not one of these roles. It keeps the permissions of the CLI you run it in, because you watch it live.

### Switching leaders

The leader does not keep the project in its own session. The state lives in plain files in the room: the board, the minutes, the jobs, the vault. So you can change leaders, change terminals or change model families halfway through.

Before you switch, the outgoing leader writes `.roomia/deliverables/handoff-leader.md` with your last messages, what to verify first, running jobs, mistakes not to repeat, open decisions and next steps. The next leader reads the handoff, then the board, the minutes and `room_status`, checks that each rule still holds and carries on. A Claude session, a Codex session and a second Claude account all start from the same place.

`roomia lead claude --resume` continues the last session that account led, `--resume ID` names one, and `--fork` resumes a copy under a new id and leaves the original alone.

From your own terminal, `roomia leader stop` ends the room's running leader (`--pid` picks one of several), and `roomia lead claude --take-over` ends it and resumes its session here. Both are refused inside an agent job or a leader session. `roomia update check` asks GitHub for the newest release, only when you run it, and `roomia crash list` and `roomia crash show` read the desktop app's crash reports.

The desktop app can end a leader that is still running, on Linux, macOS and Windows. On Windows that ends the leader's whole process tree at once, apart from the room's running jobs. `roomia rooms rename NAME` renames the project folder on macOS and Linux (on Linux it needs GNU libc), once no leader is running in the room. Renaming a room is not available on Windows yet.

## All your AIs, working at the same time

Three agents edit three worktrees at once. Every job is its own commit, so `git blame` tells you which job, and so which AI, wrote the line.

### Chairs and worktrees

A room has chairs (`chairs` under `[room]` in `room.toml`; unset, it is one or two, depending on the machine's memory and CPU threads). A headless job takes the lowest free chair. If the room is full or the agent is busy, the job waits in the queue. You can also cap one agent with `chairs` in its `routing.toml` table. `roomia jobs` lists chairs and queued jobs, and `roomia job 3` shows the job in chair 3.

In a Git workspace, each writing job gets its own worktree by default. Agents can't step on each other's files, and nothing they do touches your checkout until it lands. The first time, roomia tells you how much disk one checkout takes. Set `worktrees = false` under `[workspace]` or pass `--worktree=false` for one call to share your checkout instead. Calls then take locks on it.

### Every job is a commit

When a job ends, roomia commits its diff in the job's worktree as `Roomia chair job <id>` and lands it with a merge named `Merge roomia chair job <id>`. The job record keeps the agent, model and task for that id. So any change is reversible with plain Git, and `git blame` on a line leads to a job id and from there to the AI that wrote it. You can check this on this repository: its history is mostly those two kinds of commit.

The Project tab of the desktop app does that lookup for you. It shows the repository as a file browser, like GitHub's, and opens a file with blame in the gutter, naming the agent, model and job for every line, or saying when the line has no roomia mark. The pieces underneath are merged: the file tree, a streaming `git blame --incremental -M -C`, the attribution chain that reads job subjects, trailers and merge ancestry, a blame cache and syntax highlighting.

### Tested before it lands

The merge queue tests every job on the commit that would land. There is one queue per workspace, first in, first out. When the first jobs in it, up to four, come from the same room and merge cleanly together, they share one test run and land as one merge commit, `Merge roomia chair jobs <id> and <id>`, with each job's own commit inside. If that run fails, none of them lands that way. When the output points to one job, the others are tested again without it, and then that job by itself: it only fails if its own run fails. When the output points to no single job, the batch is cut in half and each half is tested. If one of the jobs is cancelled, or the branch moves during the run, each is tested on its own.

Before the queue, a job waits for leader review only when it left what it declared: it changed or left behind a file outside its declared paths, declared none, ran a shell command outside `expected_shell`, or had a shell whose commands roomia cannot tell (`shell_free`, or an agent whose commands it does not see). A job that already has a review stays in review. The job result and `job_status` say why in `review_reason`. Under `[merge]` in `room.toml`, `review = "always"` holds every job that changed something and `review = "none"` holds none, except a job whose starting work never landed (see below).

You can also mark a job reviewed, before or after it lands: `roomia merge review ID` shows the diff and a receipt, and `roomia merge mark-reviewed ID --receipt RECEIPT` records the mark. The Jobs tab of the desktop app does the same, and can approve, send back or reject a job that waits for review. A mark approves and lands nothing, and the leader has its own. `approver = "user"` under `[merge]` lets only you approve.

A landed job can be reverted with `roomia merge revert ID` or "Revert" in the Jobs tab: a new commit takes back that job's own changes through the same merge queue, and is refused if later changes overlap them. `unanswered_review` under `[merge]` says what happens when nobody answers a review: `wait` (the default), `land` (the job is tagged not reviewed) or `park`, optionally after `unanswered_after`.

Jobs with their own checkout do not wait for each other when they declare the same files; a conflict at merge time follows `[merge] on_conflict`. A job that writes your checkout instead (worktrees off or unavailable, or a role limited to `deliverables/`) still waits for, and holds back, other jobs on its files.

A new job whose declared files were changed by a job that is in leader review or in the merge queue starts from your branch plus that job's commit. `job_status` lists such commits as `parents`. The new job lands only after they did: until then it waits outside the queue and its phase says why. If the earlier job lands with other contents, roomia applies the new job's own change on top of what landed. If the earlier job ends without landing (rejected, cancelled, dismissed, closed or failed), roomia applies the new job's change to your branch without that work, and the leader always reviews it. A change that does not apply ends blocked, with its worktree and commit untouched.

1. The job's sealed head joins the queue and waits until it is first.
2. roomia builds the merge commit in an integration checkout and runs the `[tests]` commands for the folders the job touched there. A change of only Markdown and `docs/` pages is tested too, unless you set `skip_docs_tests = true` under `[merge]`. A folder's `cargo test` that the root `cargo test --workspace` already runs is left out, and the result names it and says why.
3. Your branch is fast-forwarded only when the tests pass and the branch has not moved since the candidate was built. If it moved, the job is retested, up to `max_retests` times (default 2), then parked.
4. A job that conflicts or fails keeps its worktree, so you or the leader can look at it. `[merge] on_conflict` says who handles a conflict: the leader (`ask_leader`, the default), the same agent, or a resolver agent you name. `roomia merge retry ID` tries again.

With `enabled = true` under `[check]` in `room.toml` (off by default), the agent gets to fix its own failures.

1. A failing command gets a second run, so one flaky failure does not count.
2. If it fails twice, the job leaves the queue and roomia resumes the same agent session with a short digest: the test names and the first lines of each error. Then the job joins the queue again. The jobs behind it do not wait.
3. It stops and returns the job blocked, with the digest, when the agent cannot resume a session, when a round leaves exactly the same failures, after `max_resumes` rounds (default 2), or when the rounds run past their token budget.

`roomia check` runs the same commands by hand and prints the digest.

## Different AIs, same memory

Even an agent called for a two-line fix has the whole project's context one command away.

### The vault

Each room has a vault: a small Git repository of plain Markdown notes with wikilinks. `roomia init` creates it, or `roomia vault init` on an existing room. Every agent in the room reads it and writes to it, whatever provider it runs on. You can open it in Obsidian, or browse the graph, the linked notes and the backlinks in the desktop app's Memory tab.

A new job does not get the vault pasted into its prompt. It gets a pointer, and two commands:

- `roomia vault notes PATH` lists the active notes attached to a file or folder. Agents run it before they edit a file.
- `roomia vault find TERM` finds the notes a term names or contains (a note, a path, an alias or a word) and answers in at most 600 bytes of pointers. The agent then opens only the notes it needs and follows their links.

Your own notes live under `user/` in the vault. From your terminal you can do with them what the app does:

- `roomia note edit NAME --file new.md` replaces a note's text; without `--file` it reads standard input.
- `roomia note delete NAME` moves a note to the vault's `.trash/`.
- `roomia vault path` prints the vault's folder, and `roomia vault open` opens it in Obsidian.

`note edit` and `note delete` are refused inside an agent job or a leader session.

The board and the minutes carry the current goal and the decisions across sessions, providers and leader changes.

### A wiki of your repo

What does this break? What does it touch? Why is it here? Why did someone do it the weird way? All of it gets written down and explained to you, so you can follow what the agents decided.

How it fills up:

- Every job leaves a session note: what was asked, what was done, what went wrong, what was learned, which decision was taken and which alternative was rejected, and what is left. roomia adds the job id, the dates and the links.
- Agents file a note only when they learn something the next reader could not get from the code: how a part works, a trap, a decision, an open problem. A job that learns nothing leaves nothing, which is fine.
- Notes are typed and sorted into folders: `files/`, `modules/`, `commands/`, `settings/`, `screens/`, `programs/`, `agents/`, `concepts/`, `decisions/`, `problems/`, `sessions/` and a daily `bulletin/`. `roomia note new TYPE "summary"` files one by hand. `user/` is yours, and nothing writes there for you.
- A note can be anchored to a file, a folder or a passage in a file (`file#needle`). When the code under the anchor changes enough, the note shows as `maybe outdated`, and as `anchor lost` when the file or passage is gone. Renames are followed.

Notes are English only for now.

## FREE MODELS!

Use millions of tokens of free AI in a single project.

Your paid plan keeps the hard problems. Docs, tests and well-specified fixes go to models that don't need a plan at all. In our small benchmark a free DeepSeek model through OpenCode passed every well-specified task, 2 to 3 times slower than the paid CLIs (see Benchmarks below).

| Source | Good for | Limit |
| --- | --- | --- |
| OpenCode free models | code review, docs, tests, small well-specified edits | A daily free allowance with no published number. One heavy day ran out after about 6 hours. roomia learns the allowance from the tokens used before each limit hit, shows an estimate in `roomia quota` and moves automatic calls elsewhere until it resets. |
| Antigravity (agy), free tier | large reviews and long-context reading | A weekly quota, read from the CLI's own `/usage`. Each call costs about 1% of the week in fixed overhead (about 10k tokens), so a few big calls beat many small ones. One agy account for now: agy keeps its login in a fixed folder and has no setting for another one. |
| Copilot, free plan | jobs that fit its role | 200 AI credits a month, read from `gh api copilot_internal/user`. |
| Local model (llama.cpp) | backlog chores, summaries, classification overnight | No quota, only your power bill. A 32k context window and slow. |
| Devin, free plan | well-scoped edits and reading when the others are busy | A daily and a weekly allowance, read from the CLI's own `/usage` screen. On the free plan only the SWE flash models (`swe-2-flash` and `swe-2-flash-medium`) and the CLI default work; the other models answer that they need Pro. |

The Cursor CLI is now Grok Build. Its Free plan reports one usage percent from `agent usage` and a monthly reset date. That percent is what is used, measured by making one small call and reading it again (2% became 3%). The Free plan accepts only the model `grok-4.7-medium` and refuses `auto`. roomia reads the usage screen at most every 10 minutes. Cursor publishes no token allowance for the Free plan, so no absolute number is given. A usage-limit failure counts as a limit, as for the other agents.

When OpenCode, agy or Devin answers that it hit a usage limit, roomia counts that as a limit and not as a failure, and an automatic call moves to the next agent. Cursor works the same way: a usage-limit failure is recorded as a limit, and its quota reads as limited until the saved reset.

The local model runs from the backlog. `roomia backlog add "task" --agent local --repeat` queues a task, and a background worker feeds approved tasks to the model one at a time. Before every job roomia checks whether the machine may run it. A control command can decide (`llm-local ok`, optional; it is where power and temperature checks live). Without one, roomia runs the checks in [local models](docs/local-models.md) and never starts or stops the server itself. Attach a verify command (`backlog add --verify`): a local model on a narrow task is fine most of the time, and once it wrote the wrong output file.

## Dry prompts

The leader rereads everything, every message. That is how a chat CLI works: each turn sends the whole conversation again, and it gets more expensive as the session grows.

Workers don't. A called agent starts a fresh session with a short prompt: the task, the files and lines to read, and pointers to the room's notes. It fetches only the notes it needs. There is no long history to drag along and no old context competing for attention. A short prompt on a new session costs far less than one more turn on a very long one.

The settings behind this live under `[calls]` in `room.toml`: `session = "fresh"`, `notes = "pointer"`, a bounded `reply_lines`, and `max_context` with `on_max_context` for a session that grows too large anyway.

## Status

Early. The core and the CLI work on Linux. The desktop app is being built: the leader terminal, the Jobs, Memory and Project tabs and the approval dialog exist, and it is not ready for everyday use yet.

Tested on Arch Linux with Hyprland, and about 90% of the testing has been done with Claude Code as the leader. Other leaders (Codex, Copilot, OpenCode, agy, Devin) and other distributions should work, but they have had much less use, so expect rough edges and please report them. Windows works through an installer script, new and checked only in CI so far (see "Install" below). macOS builds and its tests run in CI, but it is not supported yet.

The app has a Settings window with top tabs (General, Room, Agents, Appearance, Performance, Misc, About) and sub-tabs. Agents > Models marks each model and effort as Blocked, Ask or Direct and sets a default with a star. Room > Agent routing sets the highest role an agent may take without your approval. Misc > Budgets sets a cap and an ask level per account and period. Clicking a chair opens that job's chat in the centre panel; Back or Esc returns. `crates/NOTES.md` describes each page, and `docs/themes.md` covers the `[chat]` section of a theme.

Some defaults: `close.cancel_wait_s` is 35, `garden.max_parallel` 1, `posture.remind_minutes` 0, `statusline.icons` `text`, `on_finish.channel` false, `poll.files_ms` 2000 and `poll.memory_ms` 5000. `quota.near_cap_points` has no effect.

If a senior agent would run without a required sandbox, `roomia sandbox status` lists it and `roomia sandbox confirm AGENT` confirms it from a terminal. The app asks the same question in a dialog.

Versions are plain semantic versions, 0.y.z, while the project is in the Prototype stage. The stage (Prototype, Alpha, Beta or Full) is a label next to the number and is not part of it. No version tag exists yet.

## Install

Linux first, and early. On Windows, use the installer script instead ([INSTALL.md](INSTALL.md), "Path C: Windows").

1. Install Rust 1.89 or newer. The workspace uses edition 2024 and `rust-version = "1.89"` in `Cargo.toml`. CI builds on the stable toolchain.

2. Install the system packages. These are the names CI installs on Linux:

   ```bash
   sudo apt-get install -y git bubblewrap curl build-essential xdg-dbus-proxy
   ```

   For the desktop app, also install its development libraries, the list CI uses:

   ```bash
   sudo apt-get install -y libfontconfig-dev libfreetype-dev libwayland-dev libxcb1-dev libxkbcommon-dev libxkbcommon-x11-dev libx11-xcb-dev
   ```

3. bubblewrap is required, not optional. Headless calls run inside it, and roomia looks for it at `/usr/bin/bwrap`. On Ubuntu 24.04 it also needs unprivileged user namespaces, which AppArmor blocks by default. This is the setting CI uses. It relaxes a protection for the whole system, not only for roomia; INSTALL.md explains the trade-off and how to undo it:

   ```bash
   sudo sysctl -w kernel.apparmor_restrict_unprivileged_userns=0
   ```

4. Clone the repository and build:

   ```bash
   git clone https://github.com/MatMoreiraG/roomia.git
   cd roomia
   cargo build --release -p roomia-cli
   cargo build --release --manifest-path app/Cargo.toml   # optional: the desktop app
   ```

5. Put the binaries on your PATH by name. The status line, the MCP server and the app all look for `roomia` on PATH:

   ```bash
   install -Dm755 target/release/roomia ~/.local/bin/roomia
   install -Dm755 app/target/release/roomia-app ~/.local/bin/roomia-app
   ```

   Skip the second line if you did not build the app. `~/.local/bin` must be on your PATH.

6. Install and log in to at least one agent CLI, such as Claude Code or Codex, before `roomia call`. With no agent CLI installed or logged in, `roomia call auto` fails.

See [INSTALL.md](INSTALL.md) for the full guide, other distributions and a first run.

## Why

Faster, because the work runs in parallel. Several jobs at once (the chair count is yours to set), each on the window of its own subscription. Tests go to one agent, docs to another, a review to a third, and the leader keeps working while they run.

Cleaner, because every job starts from nothing. A called agent gets a fresh session: the task, a pointer to the room's notes and nothing else. It is the prompt every model would like to receive, and it is cheaper too.

Cheaper, because the right job goes to the right quota. Simple and well specified work goes to a free or small model. The hard parts go to the strong one. roomia shows every agent's quota and you decide how much of each window it may spend.

Safer to trust, because someone checks. The leader reads each result, the tests run before anything lands, and a job that conflicts or fails keeps its copy for you to look at.

Not tied to one session, because the state lives in plain files. Minutes, a board, deliverables, a cost log, the vault. Any agent starts by reading them, including a new leader after you switch.

Limits are respected, not dodged. roomia drives the official CLIs with your own logins. It does not call model APIs and it never reads the CLIs' credential files.

## What a job looks like

You tell the leader: "the parser tests are flaky and the docs are out of date, fix both."

The leader splits it. Codex takes the tests as a `senior`, because it has to run them. A free OpenCode model takes the docs as a `junior`. Each one gets its own Git worktree, so they cannot step on each other. They work at the same time, and you can keep talking to the leader or check `roomia jobs`.

When a job ends, roomia commits its changes and queues the merge. The queue runs the project's tests and fast-forwards your branch only if they pass. The leader reads each result and tells you what happened, including what it did not trust.

## Agents

| Agent | How roomia drives it | Quota |
| --- | --- | --- |
| Claude Code | `claude -p`, one or several accounts | read from its logs and rate-limit events |
| Codex | `codex exec`, one or several accounts | read from its logs and rate-limit events |
| Antigravity (agy) | headless, one account | weekly quota on free or Plus, 5-hour per-family pools on paid plans, estimated between readings |
| Copilot | `copilot -p` | AI credits from `gh api`, or a local ledger when it cannot read them |
| OpenCode | `opencode run`, including its free models | learned free allowance and local stats |
| Cursor | `agent -p` | `agent usage`; unknown until read, and an unknown agent ranks last on a tie |
| Devin | `devin -p` | its `/usage` screen; unknown until read |
| Local model | a local server (llama.cpp or LM Studio), driven through OpenCode | free |

`roomia agents --manual [agent]` prints the bundled cards that tell the leader what each agent is good at. Put what you learn about an agent in `~/.config/roomia/agents/<name>.md` and every room shows it.

A `roomia call` or MCP `call_agent` may name the plan it belongs to. Use `--plan PLAN_ID:TASK` on the CLI or `"plan": {"id": "PLAN_ID", "task": 1}` in MCP. The task number comes from the plan. A linked call updates the Jobs tab and records the plan ID in the job's vault note. Use `roomia plan dispatch PLAN_ID` or MCP `plan_dispatch` to start ready tasks with their saved prompts.

The `plan` field is no longer needed. A `--reason` is optional: any single line is recorded and shows in room status under `outside_plan_reasons`, keyed by job ID.

## What else it does

- One leader, over MCP. `roomia mcp` serves tools with concurrent calls, so status and quota answer while a delegation runs. `roomia statusline` shows running jobs in Claude Code's status line.
- Roles for called agents (`intern`, `junior`, `senior`), a folder trust prompt, protected paths and a bubblewrap sandbox. See "Safety" below.
- Profiles. A profile is one file with every room setting except quota. `roomia init NAME` builds a room from it, and the room checks the profile before it starts. A profile can mark settings the leader may change, and each change is logged.
- A background worker that feeds approved backlog tasks to the local model while your control command allows it.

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
  --edit src/header.rs \
  --reason "standalone: standalone test coverage request"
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
  vault/          the shared notes
  costs.log       tokens and time per call
  sessions.json   one session id per agent
  room.toml       workspace, roles, protected paths, call and sandbox settings
  routing.toml    tiers, weights and per-agent settings
```

Workers don't listen in real time. Before a task they read the minutes and the board, do the work and leave the result in `deliverables/`. The leader reads it and moves on. The state lives in the room and not in the leader's head, so you can change leaders and the new one picks up from the files.

## Your files

Profiles and themes live in the roomia config folder, `$XDG_CONFIG_HOME/roomia` or `~/.config/roomia` on a default setup.

| File | What it holds |
| --- | --- |
| `profiles/NAME.toml` | a room profile: every room setting except quota in one file, used by `roomia init NAME`. `standard` is built in; the rest are yours |
| `theme.toml` | the default theme file the app reads |
| `themes/NAME.toml` | extra themes offered in Settings > Appearance |
| `settings.json` | user settings, including your default profile, posture, global chair caps, status line, job completion behavior and selected theme |
| `layout.toml` | the app's pane layout. It names rooms by their full paths, so it does not carry over to a machine where the rooms are elsewhere |

On load, Roomia copies any missing `profile`, `posture`, `chairs`, `statusline` and `on_finish`
tables from legacy `config.toml` into `settings.json`, then renames the legacy file to
`config.toml.migrated`. Existing JSON tables take precedence in full. If the copy fails,
Roomia reports the error and leaves both files untouched.

Check a file before it bites:

```bash
roomia profile check NAME    # "file valid" and "ready here" are separate answers
roomia-app --check FILE      # exit 0 when the theme loads, 1 when not
```

When a theme file is wrong, the active theme stays on reload, and at startup the app falls back to `theme.toml` or the built-in Tokyo Night Storm. A profile that fails is never applied silently: `roomia init` refuses and points at `roomia profile check`. `roomia-app --theme FILE` wins over the choice in Settings > Appearance.

Guides for the files you are most likely to edit: [themes](docs/themes.md), [translations](docs/translations.md), [languages](docs/languages.md), [local models](docs/local-models.md) and [crash reports](docs/crash-report.md).

### Advanced settings

Settings shows a small set of rows by default. To see every Settings key with its default and a short description, run `roomia settings list --all`. The listing marks advanced keys and shows which file to edit. Add a key to `settings.json`, `hardware.toml`, the selected theme file, or the room’s `routing.toml` as listed, and its row appears in Settings. Turning a switch off saves `false`. Reset on an advanced row saves its default explicitly, keeping the row visible.

To read or change `settings.json` from a terminal, use `roomia settings get KEY`, `roomia settings set KEY VALUE` and `roomia settings unset KEY`. They take the keys listed for `settings.json` (with the agent's name for `AGENT`) and the model and effort marks `model_permissions.accounts.ACCOUNT.models.MODEL` and `model_permissions.accounts.ACCOUNT.efforts.EFFORT` (`blocked`, `ask` or `direct`), with the same checks as the app. `unset` removes the key, so the default applies. `set` and `unset` run only from your own terminal, not from an agent job or a leader session.

For the theme and hardware settings, `roomia theme list` shows the default theme and the files in the `themes` folder, `roomia theme show` prints the one in use and `roomia theme set NAME` chooses one (`default` goes back to `theme.toml`). Keys inside a theme file are edited in the app or by hand. `roomia hardware show` prints the Performance keys of `hardware.toml` and `roomia hardware set KEY VALUE` changes one, for example `roomia hardware set level light`. Both `set` commands run only from your own terminal. `roomia job log ID` prints a job's log, the file the app's Open log button opens.

For the room's settings, `roomia room get KEY` prints one, such as `room.chairs`, `vault.wiki` or `routing.claude.weight` (a routing key shows what `routing.toml` holds), and `roomia room set KEY VALUE` changes it with the same checks as the app. `roomia profile keep NAME` puts the room on a profile and keeps its values, `roomia profile apply NAME` takes all of the profile's values, and `roomia profile save-as NAME` saves the room's settings as a new profile. `set`, `keep`, `apply` and `save-as` run only from your own terminal, not from an agent job or a leader session.

## Safety

The leader and the user are not restricted. Everything below applies to agents roomia calls.

Folder trust. `roomia init` asks whether to trust the workspace. Existing rooms start untrusted. Use `roomia trust PATH`, `roomia untrust PATH` or `roomia trust --list`. An untrusted folder gets safe defaults, and roomia ignores extra CLI args, a `role` in `routing.toml` above the agent's built-in one, wider sandbox settings and removed protections. It may turn `[roles] senior` off, never on. You can still approve a single call above an agent's role. `roomia agents` and MCP `room_status` list what was ignored.

Roles are separate from routing tiers:

| Role | What it can do | Highest role by default for |
| --- | --- | --- |
| `senior` | Edit its own copy of the workspace and run a shell to build and test | none; raise it with `role` in `routing.toml` |
| `junior` | Edit its own copy of the workspace, including dependency files; no shell | Claude, Codex, Cursor, Devin, OpenCode, Copilot |
| `intern` | Read the workspace and write its report under `deliverables/`; no shell, no room writes, no session continuation | local, agy |

No role commits, pushes or lands. Set an agent's highest role with `role` in `routing.toml`. A call above it needs your approval. `[protect].paths` in `room.toml` lists globs no called agent may change; `.env*` is protected by default.

Previous role spellings still load. The old `default_role`, `max_role` and `roles` keys give the highest role. Roomia reports the budgets and permissions in old `[roles.NAME]` tables as obsolete. If an old `[roles.senior]` table is present, the senior switch can be written as `enabled = false` within that table.

What enforces this, and how strongly:

- Prevention with bubblewrap. Headless calls need it by default. It mounts protected paths, the room and routing configs and the approvals state read-only. Git metadata is read-only for every called agent, since no role commits. An intern gets a read-only workspace with a writable `deliverables/`. Paid CLIs keep their own permission system on top. Network stays on, because the models are remote.
- Prevention with Git hooks. Calls set `core.hooksPath` so `pre-commit`, `pre-rebase` and `pre-push` check the role. `--no-verify` bypasses hooks, and these replace project hooks for the call.
- Detection. roomia compares HEAD, refs and protected file hashes before and after each call. A violation fails the job and shows the Git commands to review before undoing. Nothing is reverted for you.

`[sandbox] home` in `room.toml` is `hide-secrets` (default; hides SSH, GPG, cloud and CLI credential folders), `private` or `real`. `backlog add` approves the exact task text, and a task edited by hand must be approved again. This is a guard against mistakes and prompt injection from a model. It is not a security boundary against a hostile program running as you.

## Your logins

roomia never stores or copies the logins your agents' CLIs manage. Your logins stay wherever each CLI keeps them. To use a saved CLI login, roomia only stores the path to the account's folder.

On Linux the sandbox hides `/run` and your session bus, which would let an agent start programs outside it (`systemd-run --user`) or reach Docker. Two CLIs, Copilot and agy, keep their login in the desktop keyring, which sits on that bus. roomia never reads it: each of them gets a bus that reaches only the keyring, through `xdg-dbus-proxy`, and fetches its own login there. Where you have a session bus and `xdg-dbus-proxy` is missing, calls to agy are refused, and Copilot runs without the keyring, with a warning. On that bus the agent, and every program it runs in that call, can read, add and overwrite any item in your keyring, not only its own login (overwriting can break the app that owns the item, or change the login a later call uses), and can make your desktop ask for the keyring password. It can't delete items, lock the keyring or reach any other service on the bus. Your keyring may hold other logins, such as the key Chrome uses for its saved passwords. Saving needs a default keyring collection: with none, agy can't save a refreshed login.

By default, `[sandbox] home` in `room.toml` is `hide-secrets`. It hides common secret paths and every configured account folder except the one the job uses, so a job sees only its own account's folder. See "Safety" for the sandbox settings.

## More than one account

If you have more than one account of a service, say a work and a personal Claude login, roomia can run each as its own agent. `roomia account add claude` makes `claude2`. It creates a private config directory, runs the CLI's own login with your subscription and registers the name. That login is the only way to add an account: roomia has no place to enter a token or API key. An account set up earlier with a saved token or key keeps working. For that account only, roomia still reads the saved file (`.roomia-secret` in the account's folder) at each call and hands the value to its CLI. `roomia account login NAME` switches it to the CLI's own login; the file stays where it is and roomia no longer reads it. To use Anthropic's API with a new key, use it through OpenCode. Then `roomia call claude2 "task" --plan none --reason "standalone: separate request"` runs on that account. `codex` works the same way. Only the child process sees the account, and roomia does not read the CLIs' own credential files.

If an account hits its limit, roomia does not retry on another account of the same service. Set `failover = true` under `[accounts]` in `room.toml` to allow it; roomia then shows a warning about provider terms. Use only accounts you own, and read your provider's terms. Sharing accounts is against the terms of most providers. Extra accounts work for Claude and Codex. Antigravity has one account for now. The CLI keeps a single login per system user, in `~/.gemini/antigravity-cli` and the system keyring, with no profile flag or config folder variable. To use two Gemini accounts today, run the second under another Linux user or inside a container (distrobox or Docker) with its own login, and use it by hand; roomia has no setting to start the CLI that way yet.

## Benchmarks

A small suite compared agents on tasks with a hidden check. The results are narrow: the tasks were well specified puzzles. In it a free DeepSeek model through OpenCode passed every well-specified task, about 2 to 3 times slower than the paid CLIs. It says nothing yet about vague specs or long sessions. Results are in `bench/RESULTS.md`.

## Plans

- The desktop app: the leader's terminal in the middle, the rooms on one side, the queue, quota and chairs a glance away.
- Windows once Linux is solid.

Platform-specific code lives behind `crates/roomia-core/src/platform/`.

## Notes

- `crates/NOTES.md` has setup and adapter details. `REFERENCES.md` lists the projects this learned from.
- Linux is the main platform. Bubblewrap is required (roomia looks for it at `/usr/bin/bwrap`). Windows builds and installs through a script, new and checked only in CI. macOS is not supported yet.
