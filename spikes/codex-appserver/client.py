#!/usr/bin/env python3
"""Drive a Codex app-server turn over stdio or the daemon WebSocket."""

import argparse
import base64
import hashlib
import json
import os
import signal
import struct
import subprocess
import sys
from collections import deque


MODEL = "gpt-6-luna"
TIMEOUT = 120
RATE_LIMITS_READ = "account/rateLimits/read"
RATE_LIMITS_UPDATED = "account/rateLimits/updated"


class RpcError(Exception):
    pass


class WebSocket:
    GUID = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"
    MAX_MESSAGE = 16 * 1024 * 1024

    def __init__(self, process):
        self.reader = process.stdout
        self.writer = process.stdin
        key = base64.b64encode(os.urandom(16)).decode("ascii")
        self.writer.write((
            "GET / HTTP/1.1\r\nHost: localhost\r\nUpgrade: websocket\r\n"
            f"Connection: Upgrade\r\nSec-WebSocket-Key: {key}\r\n"
            "Sec-WebSocket-Version: 13\r\n\r\n"
        ).encode("ascii"))
        self.writer.flush()
        status = self.reader.readline(8192).split()
        if status[:2] != [b"HTTP/1.1", b"101"]:
            raise RpcError("daemon rejected the WebSocket upgrade")
        headers = {}
        for _ in range(100):
            line = self.reader.readline(8192)
            if line == b"\r\n":
                break
            name, separator, value = line.partition(b":")
            if not separator or not line.endswith(b"\r\n"):
                raise RpcError("invalid WebSocket upgrade header")
            headers[name.lower()] = value.strip()
        else:
            raise RpcError("too many WebSocket upgrade headers")
        accept = base64.b64encode(hashlib.sha1((key + self.GUID).encode("ascii")).digest())
        connection = headers.get(b"connection", b"").lower().split(b",")
        if (headers.get(b"sec-websocket-accept") != accept
                or headers.get(b"upgrade", b"").lower() != b"websocket"
                or b"upgrade" not in [token.strip() for token in connection]):
            raise RpcError("invalid WebSocket upgrade response")

    def send_frame(self, opcode, payload):
        size = len(payload)
        header = bytes([0x80 | opcode])
        if size < 126:
            header += bytes([0x80 | size])
        elif size <= 65535:
            header += b"\xfe" + struct.pack("!H", size)
        else:
            header += b"\xff" + struct.pack("!Q", size)
        mask = os.urandom(4)
        masked = bytes(value ^ mask[index % 4] for index, value in enumerate(payload))
        self.writer.write(header + mask + masked)
        self.writer.flush()

    def send(self, message):
        self.send_frame(1, message.encode("utf-8"))

    def read_exactly(self, size):
        data = self.reader.read(size)
        if len(data) != size:
            raise RpcError("daemon WebSocket closed unexpectedly")
        return data

    def receive(self):
        fragments = None
        while True:
            first, second = self.read_exactly(2)
            final = bool(first & 0x80)
            opcode = first & 0x0F
            size = second & 0x7F
            if first & 0x70 or second & 0x80:
                raise RpcError("invalid daemon WebSocket frame flags")
            if opcode >= 8 and (not final or size > 125):
                raise RpcError("invalid daemon WebSocket control frame")
            if size == 126:
                size, = struct.unpack("!H", self.read_exactly(2))
            elif size == 127:
                size, = struct.unpack("!Q", self.read_exactly(8))
            if size > self.MAX_MESSAGE:
                raise RpcError("daemon WebSocket frame exceeds 16 MiB")
            payload = self.read_exactly(size)

            if opcode == 8:
                self.send_frame(8, payload)
                raise RpcError("daemon closed the WebSocket")
            if opcode == 9:
                self.send_frame(10, payload)
                continue
            if opcode == 10:
                continue
            if opcode == 1 and fragments is None:
                fragments = bytearray()
            elif opcode != 0 or fragments is None:
                raise RpcError("expected a daemon WebSocket text frame or continuation")
            if len(fragments) + size > self.MAX_MESSAGE:
                raise RpcError("daemon WebSocket message exceeds 16 MiB")
            fragments.extend(payload)
            if final:
                return fragments.decode("utf-8")


class AppServer:
    def __init__(self, process, websocket=None, debug=False):
        self.process = process
        self.websocket = websocket
        self.debug = debug
        self.request_id = 0
        self.notifications = deque()
        self.rate_limits = None

    def send(self, message):
        raw = json.dumps(message)
        if self.websocket:
            self.websocket.send(raw)
        else:
            self.process.stdin.write(raw + "\n")
            self.process.stdin.flush()

    def receive(self):
        while True:
            raw = self.websocket.receive() if self.websocket else self.process.stdout.readline()
            if not raw:
                raise RpcError("app-server closed stdout")
            message = json.loads(raw)
            if self.debug:
                print(raw.rstrip("\r\n"), file=sys.stderr, flush=True)
            if "method" in message and "id" in message:
                self.send({
                    "id": message["id"],
                    "error": {"code": -32601, "message": "Unsupported server request"},
                })
                continue
            if message.get("method") == RATE_LIMITS_UPDATED:
                self.rate_limits = message["params"]["rateLimits"]
            return message

    def request(self, method, params=None):
        self.request_id += 1
        request = {"id": self.request_id, "method": method}
        if params is not None:
            request["params"] = params
        self.send(request)
        while True:
            message = self.receive()
            if "method" in message:
                self.notifications.append(message)
            elif message.get("id") == self.request_id:
                if "error" in message:
                    error = message["error"]
                    raise RpcError(f"{method} ({error['code']}): {error['message']}")
                return message["result"]

    def initialize(self):
        self.request("initialize", {
            "clientInfo": {"name": "codex-appserver-spike", "version": "0.1.0"},
        })
        self.send({"method": "initialized"})

    def run_turn(self, thread_id, prompt):
        result = self.request("turn/start", {
            "threadId": thread_id,
            "input": [{"type": "text", "text": prompt, "text_elements": []}],
            "model": MODEL,
            "approvalPolicy": "never",
            "sandboxPolicy": {"type": "readOnly", "networkAccess": False},
        })
        turn_id = result["turn"]["id"]
        streamed_items = set()
        token_usage = None
        while True:
            message = self.notifications.popleft() if self.notifications else self.receive()
            method = message.get("method")
            params = message.get("params") or {}
            if params.get("threadId") != thread_id:
                continue
            if method == "turn/completed" and params["turn"]["id"] == turn_id:
                return params["turn"], token_usage
            if params.get("turnId") != turn_id:
                continue
            if method == "item/agentMessage/delta" and params["delta"]:
                streamed_items.add(params["itemId"])
                print(params["delta"], end="", flush=True)
            elif method == "item/completed":
                item = params["item"]
                if item["type"] == "agentMessage" and item["id"] not in streamed_items:
                    print(item["text"], end="", flush=True)
            elif method == "thread/tokenUsage/updated":
                token_usage = params["tokenUsage"]


def print_json(label, value):
    print(f"{label}: {json.dumps(value) if value is not None else 'unavailable'}", flush=True)


def run(server, args):
    server.initialize()
    if args.command == "ratelimits":
        print(json.dumps(server.request(RATE_LIMITS_READ), indent=2))
        return 0

    params = {"model": MODEL, "approvalPolicy": "never", "sandbox": "read-only"}
    if args.command == "new":
        params["cwd"] = os.getcwd()
        result = server.request("thread/start", params)
    else:
        params.update(threadId=args.thread_id, excludeTurns=True)
        result = server.request("thread/resume", params)

    thread_id = result["thread"]["id"]
    try:
        turn, token_usage = server.run_turn(thread_id, args.prompt)
    finally:
        print(f"\nThread ID: {thread_id}", flush=True)
    print_json("Token usage", token_usage)
    if server.rate_limits is not None:
        print_json("Rate-limit update", server.rate_limits)
    else:
        try:
            print_json("Rate limits", server.request(RATE_LIMITS_READ))
        except RpcError as error:
            print(f"Rate limits unavailable ({error})", file=sys.stderr)

    if turn["status"] != "completed":
        detail = (turn.get("error") or {}).get("message")
        print(f"Turn {turn['status']}" + (f": {detail}" if detail else ""), file=sys.stderr)
        return 1
    return 0


def deadline_expired(_signum, _frame):
    raise TimeoutError(f"app-server deadline exceeded ({TIMEOUT} s)")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--daemon", action="store_true", help="use the running daemon via stdio proxy")
    parser.add_argument("--debug", action="store_true", help="print inbound JSON to stderr")
    commands = parser.add_subparsers(dest="command", required=True)
    commands.add_parser("new").add_argument("prompt")
    resume = commands.add_parser("resume")
    resume.add_argument("thread_id")
    resume.add_argument("prompt")
    commands.add_parser("ratelimits")
    args = parser.parse_args()

    command = ["codex", "app-server"]
    if args.daemon:
        command.append("proxy")

    signal.signal(signal.SIGALRM, deadline_expired)
    signal.alarm(TIMEOUT)
    try:
        process = subprocess.Popen(
            command, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
            encoding=None if args.daemon else "utf-8",
        )
        try:
            websocket = WebSocket(process) if args.daemon else None
            status = run(AppServer(process, websocket, args.debug), args)
            process.stdin.close()
            try:
                process.wait(timeout=1)
            except subprocess.TimeoutExpired:
                pass
            return status
        finally:
            if process.poll() is None:
                process.kill()
                process.wait()
            process.stdin.close()
            process.stdout.close()
    except TimeoutError as error:
        print(error, file=sys.stderr)
        return 124
    except (RpcError, OSError, ValueError) as error:
        print(error, file=sys.stderr)
        return 1
    except KeyboardInterrupt:
        return 130
    finally:
        signal.alarm(0)


if __name__ == "__main__":
    sys.exit(main())
