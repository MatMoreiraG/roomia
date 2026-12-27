# Using roomia from the desktop apps

Some people code from the Claude desktop app's Code tab or from the Codex app and never open a terminal. The supported path for them is the MCP layer plus the vault. This page is a short setup guide. It only states what the roomia text in this repository confirms; steps that are not confirmed are marked not verified yet.

## 1. What works from a desktop app

roomia is an MCP server. You start it with `roomia mcp --room <path>`. It speaks JSON-RPC over stdin and stdout, so any client that can launch a local stdio MCP server can use it. On `initialize` it advertises the tools and the `lead` and `handoff` prompts, serves the tool list on `tools/list`, and runs each `tools/call` on its own thread, so status and quota answer while a delegated call runs.

The tools the server serves include room_status, call_agent, job_status, job_result, inbox, readmail, awaitmail, route, plan, plan_dispatch, quota, cost, agent_manual, session_note, vault_find and vault_log. The rest are job_cancel, job_continue, job_dismiss, handoff_done, job_salvage, job_review_diff, job_review_approve, job_review_send_back, job_review_reject, job_mark_reviewed, merge_close, merge_ack, agent_lesson, agent_lesson_review, backlog_approve, gemini_handoff, profile_change, append_minutes, write_board and open_command. call_agent delegates a job; job_result reads a finished job; session_note writes the leader's session note; vault_find and vault_log read the shared notes. open_command refuses Claude and Codex agent sessions; continue those with call_agent and `continue` set to the job ID.

The vault is plain Markdown. Each room keeps a vault of notes with wikilinks, on disk under the room. You can open it in Obsidian or read the files with any editor; nothing about reading it needs roomia. roomia reads the notes with `roomia vault notes PATH` and `roomia vault find TERM`. Notes are English only for now.

## 2. Setup per client

Both clients need the same two things first. Build roomia and put it on PATH by name, as the README install section does with `install -Dm755 target/release/roomia ~/.local/bin/roomia`. Create a room, for example `roomia init` in a Git repository, and trust its workspace with `roomia trust PATH`.

After that, register the MCP server so the app starts `roomia mcp --room /path/to/.roomia`. The repository shows two registration forms for the agent CLIs, and the desktop apps are not among the clients whose config the text describes.

Claude desktop app, Code tab. The repository documents Claude Code registration only, with `claude mcp add roomia -- /path/to/roomia --room /path/to/.roomia mcp`, and the local plugin that `roomia lead` installs for job notices. It has no text about how the Claude desktop app stores its MCP servers or where its config file lives. Not verified yet for the Claude desktop app.

Codex app. For the Codex CLI the repository documents `~/.codex/config.toml`:

```toml
[mcp_servers.roomia]
command = "/path/to/roomia"
args = ["--room", "/path/to/.roomia", "mcp"]
tool_timeout_sec = 660
```

Headless Codex also needs `mcp_servers.roomia.default_tools_approval_mode = "approve"` to avoid "MCP tool call requires approval". Whether the Codex app reads the same `~/.codex/config.toml` is not verified yet.

If a room is not trusted, roomia does not load its board and notes into the leader's instructions. Trust it with `roomia trust PATH` before you rely on the tools.

The terminal path is `roomia lead ACCOUNT`, which starts the agent CLI with the server already attached. The desktop apps do not use it.

## 3. What replaces the approval card when no app is open

The terminal does. A client that can show MCP forms asks you itself while the call waits. In any terminal of your own, `roomia approvals list` shows every waiting request in the registered rooms and in the room of the current folder: its id, room, what it asks, the reason, the task, the seconds left and what happens with no answer. `roomia approvals approve ID` prints the request and asks `Approve this call? [y/N]`, and `roomia approvals deny ID` refuses it. Both work only from the user's own terminal, not from a leader session or a called job.

On Windows the command needs a console as its standard input, shared with the shell that started it, and a chain of parent processes it can follow up to the desktop (Explorer) with no agent in it. It refuses when it cannot follow that chain, so it does not work over SSH, from a service or a scheduled task, or in a terminal whose launcher has exited; open a new terminal from the Start menu or the taskbar. It is weaker than on Linux and macOS: it does not stop a program of the same user that sets out to forge a terminal, for example by typing into a console. Which terminals pass has not been verified on a real Windows machine.

A waiting `roomia call` prints the command to run. A request nobody answers within 60 s expires and the call is refused; `roomia approvals policy` sets a standing decision per account. The app reads the same request files, so either one can answer.

Unattended work, such as the backlog worker or a scheduled job, files no request. At the quota ask level, or for a role above the agent's highest role, the call is refused and no job starts.

## 4. Still unchecked

These match the open questions in the issue and were not settled here.
- How the Claude desktop app registers a stdio MCP server: its config file and path. Not verified yet.
- Whether the Codex app reads `~/.codex/config.toml` for `[mcp_servers.roomia]`. Not verified yet.
- Whether call_agent, the job tools and the vault tools all work from either app. Not verified yet.
- What the desktop apps show for folder trust and for an approval request, since the card is drawn by the Roomia app or as the client's own MCP form.
- Whether `roomia mcp` runs correctly when a GUI app launches it and closes stdin, which the text does not cover.
