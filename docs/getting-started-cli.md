# Getting started with Roomia from the CLI

This guide takes you from a fresh install to a first finished job using only the command line. Each step is explained and every command is verified against the CLI source.

## Prerequisites

- Roomia CLI installed (`cargo install roomia-cli` or a release binary)
- A Git repository to work in
- At least one AI agent CLI installed and logged in (Claude Code, Codex, or another supported agent)

## 1. Create your default profile

Run the setup questionnaire. It asks for a profile name, description, which agents to include, and several room settings. Every question has a pre-selected answer; press Enter to accept it.

```sh
roomia setup
```

Options:
- `--name NAME` — set the profile name without asking
- `--yes` — accept every pre-selected answer without prompting (also used when stdin is not a terminal)
- `--ask` — force interactive prompts even when stdin is piped
- `--no-default` — do not make the new profile the default

The command writes `profiles/NAME.toml` in your Roomia config folder (`$XDG_CONFIG_HOME/roomia` or `~/.config/roomia`) and, unless `--no-default` is given, sets `profile.default` in `settings.json`.

## 2. Initialize a room in your project

Change to your Git repository and run:

```sh
roomia init
```

This creates a `.roomia` folder in the current directory using your default profile. The current folder becomes the room's workspace (the folder agents read and write).

Options:
- `--workspace DIR` — use a different workspace folder (stored in `room.toml`)
- `--temporary` — mark the room as temporary (hidden from room listings by default)
- `PROFILE` — use a specific profile instead of the default

The command refuses to run outside a Git repository. If a room already exists at `.roomia` or `./room`, it is re-initialized (missing files are added, existing files are kept).

## 3. Verify the installation

Check that your agents are installed, logged in, and configured:

```sh
roomia doctor
```

This prints a report for each agent: program path, login status, and linked CLI configuration. Fix any problems it reports before continuing.

## 4. Delegate your first task

Use `roomia call` to start a job. The minimal useful invocation names an agent (or `auto` to let routing choose), a task description, and declares file access.

```sh
roomia call auto "Add a README section explaining the build steps" --edit README.md --plan none --reason "standalone: document build steps"
```

Key flags:
- `auto` — let Roomia pick an eligible agent based on routing rules
- `"task text"` — what the agent should do (required unless `--goal` is given)
- `--goal TEXT` — what the job must achieve; can stand in for the task
- `--edit PATH` — workspace file or folder the job may edit (repeatable). A junior or senior call requires at least one of `--edit`, `--move`, or `--read`. An intern call needs none.
- `--read PATH` — workspace file or folder the job may only read (repeatable)
- `--move PATH` — workspace file or folder the job may move or rename (repeatable)
- `--path PATH` — legacy alias for `--edit` (repeatable)
- `--plan PLAN_ID:TASK` — link the call to a plan task, or `--plan none` for no plan
- `--reason TEXT` — explain the delegation; kept with the job record
- `--model MODEL` — use a specific model (without it, the call prints a model menu and waits for you to choose)
- `--category KIND` — kind of task for the model menu: build, analyze, document, or plan
- `--level 1|2|3` — size of the task for the model menu
- `--score N` — minimum score out of 10 for the category (unrated models stay eligible)
- `--role ROLE` — intern, junior, or senior (default from the agent's routing)
- `--effort LEVEL` — low, medium, high (Codex also supports ultra)
- `--preset PRESET` — low, standard, or high (sets max_context, reply lines, effort, and timeout together)
- `--timeout DURATION` — stop the call after this long without CLI output (e.g. `10m`, `3600s`)
- `--background` — return immediately and run the call in the background
- `--dry-run` — check the call without starting it; prints what would happen as JSON
- `--continue JOB` — resume the latest session or the session of a specific job
- `--from-saved JOB` — start from the saved work of a job stopped at a limit
- `--worker NAME` — worker folder a Claude or Codex agent runs with (instructions, permissions, MCP servers, skills)
- `--session-hours HOURS` — hours the leader expects its session to go on; kept with the job
- `--worktree true|false` — use a separate Git worktree for a writing call (default: true)
- `--read-only` — forbid writes to the workspace and room for this call
- `--no-report` — do not ask for the report; the reply is for a program to parse
- `--allow-unknown-model` — use a model missing from the provider cache (room-configured model lists still apply)
- `--model-reason TEXT` — optional explanation for the model choice
- `--role-reason TEXT` — why a role above the agent's highest role is needed (opens a 60 s approval card)
- `--caps-reason TEXT` — why a timeout longer than the role's default is needed (opens a 60 s approval card)
- `--max-context TOKENS` — context token limit for this call only; 0 means no limit
- `--fresh` — with `--continue` over max_context, start again with a summary
- `--estimate MINUTES` — expected duration in minutes, used for quota sizing
- `--override-quota-prediction` — override the 5 h sizing prediction (the cap still applies)
- `--expected-shell PATTERN` — for a senior call: a shell command the agent is expected to run (repeatable)
- `--shell-free REASON` — instead of `--expected-shell`: a one-line reason for open investigation
- `--conversation` — read-only call that keeps its chair for follow-up turns
- `--conversation-reason TEXT` — why a follow-up turn past the conversation's round-trip limit is needed

If you omit `--model`, the call prints a table of model choices. Use `--category build --score 8` to request at least 8 out of 10. Unrated models stay visible. Run one of the commands in the table to pick a model.

## 5. Wait for the job to finish

If you ran the call without `--background`, it blocks until the agent replies. The reply is printed to stdout.

If you used `--background`, or want to wait for a job started earlier, use:

```sh
roomia job wait JOB_ID
```

Options:
- `--timeout DURATION` — limit how long to wait
- `--provisional` — also return as soon as the agent stops and its provisional reply and diff can be read
- `--until first|all` — with multiple job IDs (pass additional IDs after the first), return when the first finishes or when all have

The job ID is printed when the call starts (e.g. `job 7f3a2b`). You can also list jobs with `roomia jobs`.

## 6. Review the job's work

When a job finishes, its changes are on a branch in a worktree. Review them before merging:

```sh
roomia merge review JOB_ID
```

This prints the commit, the diff, the list of changes, any automatic reviewer result, and a receipt token.

## 7. Approve and merge

If the work looks good, approve it with the receipt from the review step:

```sh
roomia merge approve JOB_ID --receipt RECEIPT --reason "looks good"
```

Options:
- `--drop N,N` — leave out specific changes by their numbers from the review output

The merge goes through the merge queue. When it lands, the job is marked accepted and its chair is freed.

## 8. Check the result

The changes are now on the room's workspace branch. Verify with:

```sh
git diff HEAD~1
```

Or run the room's check commands:

```sh
roomia check
```

This runs the `[tests]` commands for the changed paths and prints a digest of any failures. Exits 0 on pass, 1 on fail, 2 when it could not run.

Options:
- `--dir DIR` — checkout to check; defaults to the room's workspace
- `--base REV` — pick the commands from the paths changed since this revision (default: HEAD and untracked files)

## Common next steps

- **List rooms**: `roomia rooms` (add `--json` for machine output, `--all` to include temporary rooms)
- **Show room status**: `roomia status` (add `--json --all` for full JSON including the room index)
- **List jobs**: `roomia jobs` (add `--json` for machine output; `--wait-finish ID` to wait for a job)
- **Show job log**: `roomia job log JOB_ID` (add `--follow` to keep printing until the job ends; `--raw` for the log file as it is)
- **Show job details**: `roomia job JOB_ID` (add `--json` for machine output)
- **Set quota limits**: `roomia limits set ACCOUNT --five-hour 60 --weekly 70` (add `--room` for a room override, `--until` for an expiry)
- **Show quota limits**: `roomia limits` (add `--room DIR` for a specific room)
- **Show quota readings**: `roomia quota` (add `--refresh` to refresh stale readings)
- **Trust the workspace** (if prompted): `roomia trust` (or `roomia trust PATH`)
- **List trusted workspaces**: `roomia trust --list`
- **Open a leader session**: `roomia lead ACCOUNT` (e.g. `claude`, `codex`, `opencode`, or an extra account like `claude2`)
- **Show agent roles**: `roomia agents` (add `--manual AGENT` for a model/effort/role card, `--json` for machine output)
- **Route a task without calling**: `roomia route "task text" [--kind KIND]`
- **Propose a plan**: `roomia plan propose "goal" path1 path2...`
- **Show cost breakdown**: `roomia cost` (add `--since 24h --by agent`)
- **Run backlog worker**: `roomia worker` (Linux only; add `--once` to run one job and exit)

## Troubleshooting

- **Agent not installed**: `roomia doctor` tells you which program is missing. Install the agent's CLI and log in.
- **Workspace not trusted**: Run `roomia trust` (or `roomia trust PATH`) to allow jobs to write.
- **Quota refused**: Check `roomia quota` and `roomia limits`. Raise caps or wait for the window to reset.
- **Model marked ask**: Approve it in the app or with `roomia approvals` from another terminal. You can also choose a direct model.
- **Role above ceiling**: Provide `--role-reason "why senior is needed"` or choose a lower role.
- **Timeout too long**: Provide `--caps-reason "why longer than role default"`.
- **Job stuck at a limit**: Use `roomia merge salvage JOB_ID` to save its work and send it through the merge queue.
- **Merge blocked by tests**: Fix the failures and run `roomia merge retry JOB_ID`, or `roomia merge close JOB_ID --reason "..."` to accept without landing.
- **Leader session won't end**: `roomia leader stop [--pid PID]` from your own terminal.

## Minimal one-liner for a quick test

If you have a Git repository and Claude Code installed and logged in:

```sh
roomia setup --yes && roomia init && roomia doctor && roomia call auto "Create a file hello.txt with the text hello" --edit hello.txt --plan none --reason "test"
```

This runs setup non-interactively, creates a room, verifies the installation, and delegates a tiny task. The call will print a model menu; pick one to proceed.