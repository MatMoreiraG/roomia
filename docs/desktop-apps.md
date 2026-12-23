# Using roomia from the desktop apps

Some people code from the Claude desktop app's Code tab or from the Codex app and never open a terminal. The supported path for them is the MCP layer plus the vault. This page is a short setup guide. It only states what the roomia text in this repository confirms; steps that are not confirmed are marked not verified yet.

## 1. What works from a desktop app

roomia is an MCP server. You start it with `roomia mcp --room <path>`. It speaks JSON-RPC over stdin and stdout, so any client that can launch a local stdio MCP server can use it. On `initialize` it advertises the tools and the `lead` and `handoff` prompts, serves the tool list on `tools/list`, and runs each `tools/call` on its own thread, so status and quota answer while a delegated call runs.

The tools the server serves include room_status, call_agent, job_status, job_result, inbox, readmail, awaitmail, route, plan, plan_dispatch, quota, cost, agent_manual, session_note, vault_find and vault_log. The rest are job_cancel, job_continue, job_dismiss, handoff_done, job_salvage, job_review_diff, job_review_approve, job_review_send_back, job_review_reject, merge_close, merge_ack, agent_lesson, agent_lesson_review, backlog_approve, gemini_handoff, profile_change, append_minutes, write_board and open_command. call_agent delegates a job; job_result reads a finished job; session_note writes the leader's session note; vault_find and vault_log read the shared notes.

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

The approval card lives in the Roomia app, which reads each registered room's approval requests. When no app is open, nobody answers the card, so the ask level is the fallback.

The code in crates/roomia-cli/src/calls.rs splits calls into interactive and non-interactive. A leader's call (`roomia call`, MCP `call_agent`, plan dispatch) is interactive; unattended work such as the backlog worker is not.

For a non-interactive call the code files nothing.
- At the quota ask level, approve_at_ask returns the unattended refusal through `ensure!(options.interactive, ...)` and starts no job. The text says the agent is at its quota ask level, then "Not started: approval is asked in the Roomia app only while a leader's call waits for it, and no call is waiting on this job". The dry run reports the same refusal through dry_ask.
- A role above the agent's highest role returns the same kind of refusal from approve_role, with "Not started: approval is asked in the Roomia app only while a leader's call waits for it."
- An override of an account's call_defaults returns Ok with no card and no wait for a non-interactive call.

So for a non-interactive call the ask level fallback is a refusal, not an approval. The job does not start, nothing spends quota, and no other agent is tried in its place.

## 4. Still unchecked

These match the open questions in the issue and were not settled here.
- How the Claude desktop app registers a stdio MCP server: its config file and path. Not verified yet.
- Whether the Codex app reads `~/.codex/config.toml` for `[mcp_servers.roomia]`. Not verified yet.
- Whether call_agent, the job tools and the vault tools all work from either app. Not verified yet.
- What the desktop apps show for folder trust and for an approval request, since the card is drawn by the Roomia app.
- Whether `roomia mcp` runs correctly when a GUI app launches it and closes stdin, which the text does not cover.
