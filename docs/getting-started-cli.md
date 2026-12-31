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
- `--edit PATH` — workspace file or folder the job may edit (repeatable). A junior or senior call requires at least one of `--edit`, `--move`, or `--read`. An intern call needs none.
- `--read PATH` — workspace file or folder the job may only read (repeatable)
- `--move PATH` — workspace file or folder the job may move or rename (repeatable)
- `--plan PLAN_ID:TASK` — link the call to a plan task, or `--plan none` for no plan
- `--reason TEXT` — explain the delegation; kept with the job record
- `--model MODEL` — use a specific model (without it, the call prints a model menu and waits for you to choose)
- `--role ROLE` — intern, junior, or senior (default from the agent's routing)
- `--effort LEVEL` — low, medium, high (Codex also supports ultra)
- `--preset PRESET` — low, standard, or high (sets max_context, reply lines, effort, and timeout together)
- `--timeout DURATION` — stop the call after this long without CLI output (e.g. `10m`, `3600s`)
- `--background` — return immediately and run the call in the background
- `--dry-run` — check the call without starting it; prints what would happen as JSON
- `--continue JOB` — resume the latest session or the session of a specific job
- `--from-saved JOB` — start from the saved work of a job stopped at a limit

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
- `--until first|all` — with multiple job IDs, return when the first finishes or when all have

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

This runs the `[tests]` commands for the changed paths and prints a digest of any failures.

## Common next steps

- **List rooms**: `roomia rooms`
- **Show room status**: `roomia status`
- **List jobs**: `roomia jobs` (add `--json` for machine output)
- **Show job log**: `roomia job log JOB_ID`
- **Set quota limits**: `roomia limits set ACCOUNT --five-hour 60 --weekly 70`
- **Trust the workspace** (if prompted): `roomia trust`
- **Open a leader session**: `roomia lead claude` (or `codex`, `opencode`, etc.)

## Troubleshooting

- **Agent not installed**: `roomia doctor` tells you which program is missing. Install the agent's CLI and log in.
- **Workspace not trusted**: Run `roomia trust` (or `roomia trust PATH`) to allow jobs to write.
- **Quota refused**: Check `roomia quota` and `roomia limits`. Raise caps or wait for the window to reset.
- **Model marked ask**. Approve it in the app or with `roomia approvals` from another terminal. You can also choose a direct model.
- **Role above ceiling**: Provide `--role-reason "why senior is needed"` or choose a lower role.
- **Timeout too long**: Provide `--caps-reason "why longer than role default"`.

## Minimal one-liner for a quick test

If you have a Git repository and Claude Code installed and logged in:

```sh
roomia setup --yes && roomia init && roomia doctor && roomia call auto "Create a file hello.txt with the text hello" --edit hello.txt --plan none --reason "test"
```

This runs setup non-interactively, creates a room, verifies the installation, and delegates a tiny task.