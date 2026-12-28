# Worker logins and worker folders

Code: `crates/roomia-core/src/worker_folders.rs`, with the login commands in
`crates/roomia-cli/src/account.rs`.

## Purpose

A called Claude or Codex agent should not run with your own setup. Without this module it loads
your instructions, settings, hooks and MCP servers, and it can write your `~/.claude` or `~/.codex`.
Two things replace that:

- A worker login: one login folder per account that only called agents use.
- A worker folder: plain files that say what a called agent gets. Each role has one.

Logins and folders are for Claude and Codex, extra accounts such as `claude2` included. The other
agents get only the instructions of their role, in the prompt. The leader, the quota readers and
your own sessions keep the account's own folder.

## Instructions per role

Every called agent gets instructions for its role: what it may do, how far it goes alone, when to
stop and what to report. roomia has a built-in text for `intern`, `junior` and `senior`. It holds the
rules a leader would otherwise repeat in each prompt, such as no test suite, no commits and only the
declared files. The role still sets the permissions, and these files only tell the agent how to work.

They are plain files in roomia's config folder, made at the first call of each role or at
`roomia worker login`:

```text
workers/intern/instructions.md
workers/junior/instructions.md
workers/senior/instructions.md
```

Edit one and the next call uses it. To go back to the built-in text:

```sh
roomia worker reset junior
```

The text it replaces is kept in `instructions.old.md` in the same folder, and the other files of the
folder stay as they are. For a folder in the room, delete it to use the global one again.

| Agent | How it gets the instructions |
|---|---|
| Claude | `--append-system-prompt-file`, with and without the worker login |
| Codex | `-c developer_instructions=...`, with and without the worker login |
| agy, OpenCode, Cursor, Copilot, Devin, local | in the prompt |

`worker.instructions` in the job record and result is the file that was used, and `roomia call`
prints it to stderr. It is missing when the folder has no instructions or the file is empty.

## Sign in once per account

```sh
roomia worker login claude
roomia worker logins
```

`login` runs the CLI's own login with `CLAUDE_CONFIG_DIR` or `CODEX_HOME` set to
`worker-logins/<account>` in roomia's config folder (`~/.config/roomia` on Linux). `logins` lists
every Claude and Codex account and whether that folder is signed in.

roomia never reads, copies or writes the credentials in that folder. It runs the CLI's status
command (`claude auth status`, `codex login status`) and uses only the exit status, which it keeps
for 60 seconds.

Until the folder is signed in, a call uses the account's own folder, settings and permissions, and
only the instructions of its worker folder. The job result says so in one line, in `worker.note`,
with the command to run. `roomia call` prints that line to stderr. A config folder that is not a
registered account has no worker login.

Your own instructions are left out before the sign-in only where the CLI has an option for it:

| Agent | Your own instructions without a worker login |
|---|---|
| Claude, account folder other than `~/.claude` | `CLAUDE.md` left out with `--setting-sources project,local`. The account's `settings.json` is passed again with `--settings`, so its sign-in, hooks and permissions stay. |
| Claude, account folder `~/.claude` | `~/.claude/CLAUDE.md` and `~/.claude/rules/` left out with a `claudeMdExcludes` setting, because dropping the `user` source does not leave them out of a checkout below your home folder. The `user` source stays for the settings, so your personal skills and agents load too. |
| Claude with `--settings` or `--setting-sources` in its routing `args` | may load, and the note says so |
| Codex | `AGENTS.md` may load, and the note says so |
| agy, OpenCode, Cursor, Copilot, Devin, local | may load, and the note says so |

With the first of these, the account's settings go before those of the project, and other parts of
your own Claude setup that are not in `settings.json`, such as your personal skills, commands and
agents, are left out with the `user` source too.

Every called Claude agent, with or without a worker login, runs with
`CLAUDE_CODE_DISABLE_AUTO_MEMORY=1`. The leader does not. A `CLAUDE.md` in a folder above the
checkout, such as `~/CLAUDE.md`, counts as the project's and still loads.

Signed in means the status command exits with 0, and not signed in means it exits with 1. When the
worker login folder exists and the answer is neither (the command could not run, took more than
10 seconds or exited with another code), the call is refused before anything is spent. It does not
fall back to the account's own folder, because it could then change your own setup. The message
names `roomia worker logins` and `roomia worker login <account>`. This answer is not kept for 60
seconds, so the next call asks again. With `auto`, the call is refused when this happens to the
first agent, and a later agent with this problem is left out.

A call that was queued before you signed in, and that starts a fresh session after it, uses the
worker login and the worker folder it named. A call that continues a session and a review round
keep the folder they were planned or ran with.

## What is in a worker folder

| File or folder | Claude | Codex |
|---|---|---|
| `instructions.md` | `--append-system-prompt-file` | `-c developer_instructions=...` |
| `claude-settings.json` (permissions, hooks) | `--settings` | not used |
| `mcp.json` (an `mcpServers` object) | `--mcp-config` | one `-c mcp_servers.<name>=...` per server |
| `skills/<name>/SKILL.md` | `--plugin-dir` with the worker folder | no option, the job note says so |
| `plugins/<name>/` | one `--plugin-dir` per plugin | no option, the job note says so |

Every part is optional. A file may have at most 64 KiB. Codex gets `instructions.md` escaped in one
argument, which must stay under 128 KiB, so a file with many line breaks or other escaped characters
can be refused below 64 KiB. roomia reads the folder again for each call,
so a change applies to the next call. Nothing is copied into the login folder, so jobs with
different worker folders can run at the same time.

Claude also gets `--setting-sources project` and `--strict-mcp-config`. Codex also gets
`--ignore-user-config`.

## Choose a folder for a call

Pass `worker` to `call_agent` or `--worker NAME` to `roomia call`. The folder with that name is used:
the one in the room folder (`.roomia/workers/<name>/`) when the room is trusted, else the one in
roomia's config folder.

Without a name, the call takes the first of these that exists:

1. `workers/<role>/` in the room folder, only when the room is trusted.
2. `workers/default/` in the room folder, only when the room is trusted.
3. `workers/<role>/` in roomia's config folder.
4. `workers/default/` in roomia's config folder, when you changed it.
5. The built-in folder of the role, which roomia then makes at place 3.

So a `default` you edited stays in use for every role, and roomia makes no role folders beside it.
Run `roomia worker reset ROLE` to start using one for a role. A `default` that still is as roomia made
it is passed over. roomia never changes an existing folder; only `reset` does, and only its
instructions.

The `worker` field of the job records the login (`worker` or `account`), the instructions file and,
with the worker login, the folder name and its path. A dry run shows the same and creates nothing.

A continued job uses the folder of its role unless the call names one. A review round, a fix round
and a conversation keep the folder of their job.

## What still loads

- The repository's instructions (`CLAUDE.md`, `AGENTS.md`) and its project settings
  (`.claude/settings.json`, and `.codex/config.toml` in a trusted room).
- Settings that an administrator manages for the machine.

These do not load with a worker login:

- Your own `CLAUDE.md` or `AGENTS.md`, and your settings, hooks and MCP servers.
- `.claude/settings.local.json` in the project. It is your private file for your own sessions.
- `.mcp.json` in the project. The worker folder decides the MCP servers. Copy a server into
  `mcp.json` to give it to called agents.
- The default model in your Codex `config.toml`. Name the model in the call instead.
- Tokens, keys and gateway addresses in the environment of your shell.

## What it refuses

All of these are refused before a job exists, also while the worker login is not signed in:

- An unknown name.
- A name with a path separator, a leading dot or anything but letters, digits, `-`, `_` and `.`.
- A folder, or anything in it, that links to a place outside.
- A room `workers` folder that is itself a link.
- A file that is not valid, and `"defaultMode": "bypassPermissions"` in `claude-settings.json`. The
  role sets the permissions of a call.
- `worker` on a call to another agent. With `auto`, only Claude and Codex are considered.
- `worker` on the next turn of a conversation.

## Sessions and quota

A CLI keeps its sessions in its login folder. A session saved under the account's own folder cannot
be resumed from the worker login, or the other way around. Such a call starts a fresh session with a
summary, and a warning says why. A conflict or review round that needs the old session fails with the
same reason. `roomia open` refuses Claude and Codex agent sessions because the agent can write to
the login folder. Resume with `roomia call AGENT "..." --continue JOB`.

Both folders belong to the same account, so the quota is the same. The Codex reader takes the newest
reading of the two session folders. Claude readings come from the events of the call and are saved
per account, as before.

## What a called agent can write

The sandbox gives a called agent the worker folders of the room and of the config folder read-only,
whatever its role, also when it may write reports into the room. With a worker login your own
`~/.claude`, `~/.claude.json`, `~/.codex` and `~/.agents` are not writable either. On Linux, a call
that edits the shared checkout could create the ones that are missing, so roomia first makes them
itself: empty folders, and a `.claude.json` with `{}`. They stay after the call. If one of them is a
broken link, the call is refused. The agent can write in the login folder, because
the CLI keeps its sessions there. In the Codex login folder the global `AGENTS.md`,
`AGENTS.override.md` and `rules/` are read-only, so that one call cannot leave instructions for the
next.

This holds only when the call runs in an enforced sandbox:

| Platform | Sandbox | Read-only worker folders |
|---|---|---|
| Linux | bubblewrap | enforced |
| macOS and Windows | roomwrap, with the same mounts | enforced only while roomwrap runs the call |
| Any, with `sandbox = "off"` | none | not enforced |
| Any, with `sandbox = "best-effort"` and no sandbox available | none | not enforced |

Without a sandbox nothing stops a write. The check after the call reports a change to the room's
`workers` folder, and it does not look at the global one.

The Codex `hooks` file and the `skills` folder of a login folder are not protected from the call that
uses that login.

## Things to know

- Every called agent can read the worker folders. Do not put secrets in them. Codex also gets the
  `env` values of `mcp.json` as command arguments, which other programs on the machine can see.
- A headless Claude call cannot ask, so an MCP tool needs an allow rule in
  `claude-settings.json`, such as `"mcp__docs"`.
- A CLI or tool installed inside `~/.claude` or `~/.codex` is hidden from these calls, as it is for
  extra accounts.
- `roomia account remove` also deletes the worker login folder of that account.

## Main functions

- `for_call` decides, before anything is spent, which login, folder and instructions a call uses.
- `bind` looks the folder up again when the job starts, because it or the room's trust may have
  changed while the job waited, and makes a built-in one that is missing. It decides a fresh call
  without a worker login again, in case the login was signed in meanwhile.
- `prepare` builds the CLI options just before the CLI starts: `options` with the worker login,
  `account_options` without it.
- `prompt_text` gives the instructions as a part of the prompt, for the agents without folders.
- `Places::for_role` is the lookup order, and `Places::find` finds a folder by name and checks its
  links.
- `built_in` holds the built-in texts, and `reset` puts one back.
- `login_dir` and `login_account` map an account to its worker login folder.
- `ensure_role_folders` creates the global folders of the roles.
