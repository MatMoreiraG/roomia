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


## Stable transport (task 2)

With CLI 0.167.0, `codex app-server proxy` copies stdin and stdout bytes
unchanged between the client and the Unix control socket. The daemon
connection recorded above performs an HTTP WebSocket upgrade and exchanges
JSON-RPC in WebSocket frames. The proxy's `--sock` option selects the socket.
Its help lists no framing mode, and it rejects `--stdio`. The parent
`codex app-server --stdio` serves newline-delimited JSON-RPC on a separate
process. The generated schema describes the RPC payloads, including
`thread/resume` and `thread/loaded/list`. The local searches found the
installed CLI and generated schema but no matching standalone Codex source
or app-server transport documentation.

A new thread and a subsequent stdio resume each returned `OK` using the
client's built-in `gpt-6-luna` model. With a first stdio server holding the
same thread open, a second process failed at `thread/resume` with RPC
`-32600` and “already has an active writer,” before submitting a turn.
The sequential resume succeeded after the first process exited.

Both managed daemon start attempts failed at the socket-directory ownership
or mode check, even though the directory appeared owned by the current UID
with mode 0700. A foreground Unix listener in a fresh workspace directory
also failed the check. No daemon became ready, so no daemon was stopped.
The mock-socket probe below verified byte transparency independently of the
daemon. The earlier daemon WebSocket result was not rerun and no
`--proxy-stdio` mode was added.

```sh
timeout 30s codex --version
timeout 30s codex app-server --help
timeout 30s codex app-server proxy --help
timeout 30s codex app-server daemon --help
timeout 30s rg -n 'excludeTurns|thread/resume|thread/loaded/list' schema/v2/ThreadResumeParams.json schema/ClientRequest.json
timeout 30s codex app-server proxy --stdio
timeout 30s codex app-server daemon version
timeout 30s codex app-server daemon start
timeout 30s bash -c 'set -eu; socket_dir=$(mktemp -d "$PWD/.task2-socket.XXXXXX"); printf "%s\n" "$socket_dir"; timeout 30s codex app-server --listen "unix://$socket_dir/control.sock"'
timeout 110s python3 client.py new 'Reply with OK.'
timeout 110s env PYTHONDONTWRITEBYTECODE=1 python3 - <<'LOCK'
import subprocess
import client

thread = "01a23170-378b-7071-bc8f-0e6c97a85a58"
with subprocess.Popen(["timeout", "100s", "codex", "app-server", "--stdio"],
                      stdin=subprocess.PIPE, stdout=subprocess.PIPE, encoding="utf-8") as owner:
    server = client.AppServer(owner)
    server.initialize()
    server.request("thread/resume", {"threadId": thread, "excludeTurns": True})
    print("Owner loaded:", thread in server.request("thread/loaded/list", {})["data"], flush=True)
    test = subprocess.run(["timeout", "50s", "python3", "client.py", "resume", thread, "Reply with OK."])
    print("Second process exit:", test.returncode, flush=True)
    owner.stdin.close()
    owner.wait(timeout=10)
LOCK
timeout 60s python3 client.py resume 01a23170-378b-7071-bc8f-0e6c97a85a58 'Reply with OK.'
timeout 30s python3 - <<'RELAY'
import socket
import subprocess
import tempfile
from pathlib import Path

payload = b'{"id":1,"method":"initialize"}\n'
reply = b'\x81\x02OK'
with tempfile.TemporaryDirectory(prefix=".task2-relay-", dir=".") as directory:
    path = str(Path(directory) / "control.sock")
    with socket.socket(socket.AF_UNIX) as listener:
        listener.settimeout(5)
        listener.bind(path)
        listener.listen()
        with subprocess.Popen(["timeout", "30s", "codex", "app-server", "proxy", "--sock", path],
                              stdin=subprocess.PIPE, stdout=subprocess.PIPE) as proxy:
            proxy.stdin.write(payload)
            proxy.stdin.flush()
            conn, _ = listener.accept()
            with conn, conn.makefile("rb") as reader:
                conn.settimeout(5)
                assert reader.read(len(payload)) == payload
                conn.sendall(reply)
                conn.shutdown(socket.SHUT_WR)
            assert proxy.communicate(timeout=5)[0] == reply
            assert proxy.returncode == 0
print("Proxy relayed the JSON line and WebSocket frame byte for byte.")
RELAY
```

With a working daemon and an idle TUI on the throwaway thread, run
`timeout 60s python3 client.py --daemon resume THREAD_ID 'Reply with OK.'`
and check whether the prompt and reply appear live in the TUI. Run
`timeout 60s python3 client.py resume THREAD_ID 'Reply with OK.'`
while the same TUI is open to check whether its session holds the writer
lock against a separate stdio server.
