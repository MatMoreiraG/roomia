# Codex app-server spike

`schema/` comes from Codex CLI 0.167.0. Stdio uses newline-delimited JSON-RPC. The daemon uses WebSocket over `codex app-server proxy`. Upgrade over HTTP and mask outbound text frames.

- `initialize` takes client info and optional capabilities. Send `initialized` after the reply.
- `thread/start` creates a thread. `thread/resume` loads or rejoins by ID and returns live-resume state.
- `thread/read` takes a snapshot. `thread/loaded/list` lists loaded threads. `thread/unsubscribe` drops the subscription.
- `turn/start` takes typed input and returns a turn ID. `turn/interrupt` takes thread and turn IDs.
- `item/agentMessage/delta` streams text. `item/completed` carries the final item. `turn/completed` carries status and errors.
- `thread/tokenUsage/updated` carries last and cumulative counts.
- `account/read` reports account info. `account/usage/read` reports usage.
- `account/rateLimits/read` returns `rateLimits` and optional per-limit snapshots. `account/rateLimits/updated` sends sparse updates.

Resume and unsubscribe handle subscriptions. There is no separate attach or writer-handoff RPC. The schema leaves event fan-out and concurrent turns unspecified. The first shared-daemon test streamed one turn to an idle TUI (see `../RESULTS.md`).

Use the printed or TUI thread ID for THREAD_ID. Put `--debug` before the subcommand to dump inbound JSON to stderr.

```sh
python3 client.py new "Reply with hello."
python3 client.py resume THREAD_ID "Reply with hello again."
python3 client.py ratelimits
codex app-server daemon start
codex resume THREAD_ID
python3 client.py --daemon resume THREAD_ID "Reply with hello from the proxy."
python3 client.py --daemon ratelimits
```

## Transport and writer lock

`codex app-server proxy --sock` relays bytes to the Unix socket unchanged. The mock below relayed a JSON line and a WebSocket frame. The proxy rejects `--stdio` and offers no framing flag. `codex app-server --stdio` runs a separate process.

The built-in `gpt-6-luna` model returned OK on new and sequential stdio resume. A second stdio process hit `-32600`, "already has an active writer", at `thread/resume` while the first held the thread. After that process exited, resume worked.

Two managed daemon starts and a fresh foreground Unix listener failed the socket-directory owner or mode check despite apparent current UID ownership and mode 0700. The daemon never became ready in this run. The earlier WebSocket result stands. No `--proxy-stdio` mode was added.

Set the shell variable `THREAD_ID` to the thread created by the new call before running the lock probe.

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
timeout 110s env PYTHONDONTWRITEBYTECODE=1 THREAD_ID="$THREAD_ID" python3 - <<'LOCK'
import os
import subprocess
import client

thread = os.environ["THREAD_ID"]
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
timeout 60s python3 client.py resume "$THREAD_ID" 'Reply with OK.'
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

With a working daemon and an idle TUI on the same thread, use `timeout 60s python3 client.py --daemon resume THREAD_ID 'Reply with OK.'` to check live fan-out. Use `timeout 60s python3 client.py resume THREAD_ID 'Reply with OK.'` to check the separate stdio writer lock.
