# Worker logins and worker folders

Code: `crates/roomia-core/src/worker_folders.rs`, with the login commands in
`crates/roomia-cli/src/account.rs`.

## Purpose

A called Claude or Codex agent should not run with your own setup. Without this module it loads
your instructions, settings, hooks and MCP servers, and it can write your `~/.claude` or `~/.codex`.
Two things replace that:

- A worker login: one login folder per account that only called agents use.
- A worker folder: plain files that say what a called agent gets.

This covers Claude and Codex, extra accounts such as `claude2` included. Other agents are unchanged.
The leader, the quota readers and your own sessions keep the account's own folder.

## Sign in once per account

```sh
roomia worker login claude
roomia worker logins
```

`login` runs the CLI's own login with `CLAUDE_CONFIG_DIR` or `CODEX_HOME` set to
`worker-logins/<account>` in roomia's config folder (`~/.config/roomia` on Linux). `logins` lists
every Claude and Codex account and whether that folder is signed in.

The login and the status command run in the sandbox (Claude's not on macOS, where its login is in the
Keychain), so they need `bwrap` or roomwrap, also in a room with `sandbox = "off"`. Open the sign-in
address the CLI prints. A CLI installed in a folder the sandbox hides, such as `~/.codex`, can't run
there: install it another way.

roomia never reads, copies or writes the credentials in that folder. It runs the CLI's status
command (`claude auth status`, `codex login status`) and uses only the exit status, which it keeps
for 60 seconds.

Until the folder is signed in, a call runs as it did before, with the account's own folder. The job
result says so in one line, in `worker.note`, with the command to run. `roomia call` prints that line
to stderr. A config folder that is not a registered account has no worker login.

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

roomia looks for a folder in this order:

1. `workers/<name>/` in the room folder (`.roomia/workers/<name>/`), only when the room is trusted.
2. `workers/<name>/` in roomia's config folder.

roomia creates the global `default` when it is missing, at `roomia worker login` or at the first call
that needs it. It never changes an existing one. To go back to the first version, delete the folder.

## Choose a folder for a call

Pass `worker` to `call_agent` or `--worker NAME` to `roomia call`. Without it the call uses
`default`, the room's one first. The `worker` field of the job records the login (`worker` or
`account`), the folder name and its path.

A continued job uses `default` unless the call names a folder. A review round, a fix round and a
conversation keep the folder of their job.

## What still loads

- The repository's instructions (`CLAUDE.md`, `AGENTS.md`) and its project settings
  (`.claude/settings.json`, and `.codex/config.toml` in a trusted room).
- Settings that an administrator manages for the machine.

These do not load with a worker login:

- `.claude/settings.local.json` in the project. It is your private file for your own sessions.
- `.mcp.json` in the project. The worker folder decides the MCP servers. Copy a server into
  `mcp.json` to give it to called agents.
- The default model in your Codex `config.toml`. Set it in roomia's settings instead.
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
same reason. `roomia open` starts the CLI in the login folder that has the session.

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

- `for_call` decides, before anything is spent, which login and folder a call uses.
- `bind` looks the folder up again when the job starts, because it or the room's trust may have
  changed while the job waited. It decides a fresh call without a worker login again, in case the
  login was signed in meanwhile.
- `prepare` builds the CLI options from the folder just before the CLI starts.
- `resolve` finds a folder by name and checks its links.
- `login_dir` and `login_account` map an account to its worker login folder.
- `ensure_default` creates the global `default`.
