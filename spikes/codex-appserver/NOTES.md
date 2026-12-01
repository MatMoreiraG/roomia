# Codex app-server spike

Generated `schema/` from Codex CLI 0.167.0. An offline handshake confirmed
newline-delimited JSON-RPC on stdio. The daemon uses WebSocket over
`app-server proxy`. The client upgrades over HTTP and masks outbound text frames.

- `initialize` takes client info and optional capabilities. Send `initialized`
  as a notification after the response.
- `thread/start` creates a thread and returns its ID.
- `thread/resume` loads or rejoins a thread by ID and returns live-resume state.
- `thread/read` reads a snapshot. `thread/loaded/list` lists in-memory threads.
- `thread/unsubscribe` drops the connection's subscription.
- `turn/start` submits typed user input and returns a turn ID.
- `turn/interrupt` requests interruption by thread and turn ID.
- `item/agentMessage/delta` streams text. `item/completed` carries the final item.
- `turn/completed` carries the final turn status and any error.
- `thread/tokenUsage/updated` carries last and cumulative token counts.
- `account/read` returns account info. `account/usage/read` exposes usage.
- `account/rateLimits/read` returns `rateLimits` and optional per-limit
  snapshots. `account/rateLimits/updated` sends sparse rolling updates.

The schema exposes no separate thread attach/subscribe or writer-handoff RPC.
Resume plus unsubscribe is the subscription surface. Sharing one loaded thread
via the daemon is the candidate for TUI and headless access through one writer.
The schema does not establish second-client event fan-out or concurrent turn
behavior. Test with an idle TUI first, leaving it open while the proxy sends a
turn. A separate app-server process can still encounter the active writer lock.

Run here using the printed or TUI thread ID for THREAD_ID. Add `--debug` before
the subcommand to print raw inbound JSON to stderr on either transport.

```sh
python3 client.py new "Reply with hello."
python3 client.py resume THREAD_ID "Reply with hello again."
python3 client.py ratelimits
codex app-server daemon start
codex resume THREAD_ID
python3 client.py --daemon resume THREAD_ID "Reply with hello from the proxy."
python3 client.py --daemon ratelimits
```
