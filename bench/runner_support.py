"""Subprocess and usage helpers for the benchmark."""

import json
import signal
import subprocess
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
ROOMIA = ROOT / "target/release/roomia"


def command(agent, model, prompt):
    short_model = ["-m", model] if model else []
    long_model = ["--model", model] if model else []
    if agent == "codex":
        return ["codex", "exec", "--skip-git-repo-check", "--sandbox",
                "workspace-write", "--json", *short_model, "--", prompt]
    if agent == "claude":
        return ["claude", "-p", prompt, "--output-format", "stream-json",
                "--verbose", "--permission-mode", "acceptEdits", "--allowedTools",
                "Bash", "Read", "Edit", "Write", "Glob", "Grep", *long_model]
    if agent == "agy":
        return ["agy", "-p", prompt, "--output-format", "json", *long_model]
    return ["opencode", "run", "--standalone", "--archived", *short_model, prompt]


def execute(argv, cwd, timeout, *, stdin=None, env=None):
    with tempfile.TemporaryFile() as output:
        try:
            process = subprocess.Popen(
                argv, cwd=cwd, env=env, start_new_session=True,
                stdin=subprocess.DEVNULL if stdin is None else subprocess.PIPE,
                stdout=output, stderr=subprocess.DEVNULL,
            )
        except OSError as error:
            return "", str(error)
        try:
            process.communicate(stdin, timeout=timeout)
            error = None if process.returncode == 0 else f"exit {process.returncode}"
        except subprocess.TimeoutExpired:
            try:
                os.killpg(process.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            process.wait()
            error = f"timeout after {timeout}s"
        output.seek(0)
        return output.read().decode("utf-8", errors="replace"), error


def events(output):
    try:
        decoded = json.loads(output)
    except ValueError:
        decoded = None
    if isinstance(decoded, dict):
        yield decoded
    elif isinstance(decoded, list):
        yield from (item for item in decoded if isinstance(item, dict))
    else:
        for line in output.splitlines():
            try:
                item = json.loads(line)
            except ValueError:
                continue
            if isinstance(item, dict):
                yield item


def telemetry(agent, output, room):
    totals = dict.fromkeys(("input", "cached", "output"))
    rate = None
    for event in events(output):
        kind = event.get("type")
        if agent == "claude" and kind == "rate_limit_event":
            if isinstance(event.get("rate_limit_info"), dict):
                rate = event["rate_limit_info"]
        if agent == "codex" and kind == "turn.completed":
            usage = event.get("usage", {})
            counts = (usage.get("input_tokens"), usage.get("cached_input_tokens"),
                      usage.get("output_tokens"))
        elif agent == "claude" and kind == "result":
            usage = event.get("usage", {})
            counts = (usage.get("input_tokens"), usage.get("cache_read_input_tokens"),
                      usage.get("output_tokens"))
            if counts[0] is not None:
                counts = (counts[0] + (counts[1] or 0) +
                          (usage.get("cache_creation_input_tokens") or 0), *counts[1:])
        elif agent == "opencode" and kind == "step_finish":
            usage = event.get("part", {}).get("tokens", {})
            counts = (usage.get("input"), usage.get("cache", {}).get("read"),
                      usage.get("output"))
        else:
            usage = event.get("usage") or event.get("stats") or {}
            counts = (usage.get("input_tokens", usage.get("input")),
                      usage.get("cached_input_tokens", usage.get("cache_read_tokens", usage.get("cached"))),
                      usage.get("output_tokens", usage.get("output")))
        for key, count in zip(totals, counts):
            if isinstance(count, int) and count >= 0:
                totals[key] = (totals[key] or 0) + count
    if rate is not None:
        from datetime import datetime, timezone

        keys = ("rateLimitType", "utilization", "resetsAt")
        clean = {key: rate[key] for key in keys if key in rate}
        windows = rate.get("unifiedWindows")
        if isinstance(windows, dict):
            clean["unifiedWindows"] = {
                name: {key: value[key] for key in keys if key in value}
                for name, value in windows.items()
                if name in ("five_hour", "seven_day") and isinstance(value, dict)
            }
        (room / "claude-rate.json").write_text(json.dumps({
            "type": "rate_limit_event", "rate_limit_info": clean,
            "written_at": datetime.now(timezone.utc).isoformat(),
        }), encoding="utf-8")
    return totals


def initialize_room(room):
    if ROOMIA.is_file():
        execute([str(ROOMIA), "--room", str(room), "init"], ROOT, 30)


def quota(agent, room):
    if not ROOMIA.is_file():
        return None
    requests = [
        {"id": 1, "method": "initialize", "params": {
            "protocolVersion": "2025-03-26", "capabilities": {},
            "clientInfo": {"name": "bench", "version": "1"},
        }},
        {"method": "notifications/initialized"},
        {"id": 2, "method": "tools/call", "params": {
            "name": "quota", "arguments": {"agent": agent},
        }},
    ]
    payload = "".join(json.dumps({"jsonrpc": "2.0", **request}) + "\n"
                      for request in requests)
    output, error = execute([str(ROOMIA), "--room", str(room), "mcp"], ROOT,
                            30, stdin=payload.encode())
    if not error:
        for reply in events(output):
            result = reply.get("result", {})
            if reply.get("id") == 2 and not result.get("isError"):
                try:
                    payload = json.loads(result["content"][0]["text"])
                    return next((item for item in payload["quotas"]
                                 if item.get("agent") == agent), None)
                except (KeyError, IndexError, ValueError, TypeError):
                    return None
    return None
