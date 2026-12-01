#!/usr/bin/env python3
"""Drive an interactive CLI inside a PTY with a scripted, deadline-bound sequence of steps.

Usage: ptydrive.py LOGPREFIX STEPS_JSON -- cmd args...

STEPS_JSON is a JSON list of steps:
  ["wait", REGEX, TIMEOUT_S]   wait until REGEX matches the ANSI-stripped output received since the last mark
  ["mark"]                     reset the "since" point for subsequent waits
  ["send", TEXT]               write TEXT to the PTY (\r for Enter); sent char by char with a small delay
  ["sendraw", TEXT]            write TEXT in one go
  ["sleep", SECONDS]           keep pumping output for SECONDS
  ["rss", LABEL]               record total RSS (kB) of the process tree
  ["stop"] / ["cont"]          SIGSTOP / SIGCONT the whole process tree
  ["quiet", SECONDS, TIMEOUT]  wait until no output for SECONDS (bounded by TIMEOUT)
A failed wait records an error and the script continues. The child is always killed at the end.
Results go to LOGPREFIX.raw (raw bytes), LOGPREFIX.txt (ANSI-stripped) and a JSON summary on stdout.
Common terminal queries (cursor position, device attributes, colors) are answered so TUIs don't block.
"""
import json, os, pty, re, select, signal, sys, time

ANSI = re.compile(rb"\x1b\[[0-?]*[ -/]*[@-~]|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)|\x1b[PX^_][^\x1b]*\x1b\\|\x1b[@-Z\\-_]|\r")
MOVE = re.compile(rb"\x1b\[\d*[CG]")
REPLIES = [
    (b"\x1b[6n", b"\x1b[1;1R"),                       # cursor position report
    (b"\x1b[c", b"\x1b[?62;22c"), (b"\x1b[0c", b"\x1b[?62;22c"),  # primary device attributes
    (b"\x1b[>c", b"\x1b[>1;10;0c"), (b"\x1b[>0c", b"\x1b[>1;10;0c"),
    (b"\x1b]10;?\x07", b"\x1b]10;rgb:dddd/dddd/dddd\x07"), (b"\x1b]11;?\x07", b"\x1b]11;rgb:1111/1111/1111\x07"),
    (b"\x1b]10;?\x1b\\", b"\x1b]10;rgb:dddd/dddd/dddd\x1b\\"), (b"\x1b]11;?\x1b\\", b"\x1b]11;rgb:1111/1111/1111\x1b\\"),
    (b"\x1b[?u", b"\x1b[?0u"),                         # kitty keyboard protocol query
    (b"\x1b[14t", b"\x1b[4;800;1200t"), (b"\x1b[18t", b"\x1b[8;40;120t"),
]


def tree(pid):
    out, todo = [], [pid]
    while todo:
        p = todo.pop()
        out.append(p)
        try:
            for t in os.listdir(f"/proc/{p}/task"):
                with open(f"/proc/{p}/task/{t}/children") as f:
                    todo += [int(x) for x in f.read().split()]
        except OSError:
            pass
    return out


def rss_kb(pid):
    total, procs = 0, []
    for p in tree(pid):
        try:
            with open(f"/proc/{p}/status") as f:
                st = f.read()
            name = re.search(r"Name:\s*(\S+)", st).group(1)
            kb = int(re.search(r"VmRSS:\s*(\d+)", st).group(1))
            total += kb
            procs.append(f"{name}:{kb}")
        except (OSError, AttributeError):
            pass
    return total, procs


def main():
    sep = sys.argv.index("--")
    prefix, steps, cmd = sys.argv[1], json.loads(sys.argv[2]), sys.argv[sep + 1:]
    env = dict(os.environ, TERM="xterm-256color", COLUMNS="120", LINES="40")
    pid, fd = pty.fork()
    if pid == 0:
        os.execvpe(cmd[0], cmd, env)
    import fcntl, struct, termios
    fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", 40, 120, 0, 0))
    raw = open(prefix + ".raw", "wb")
    buf = bytearray()   # all output
    mark = 0
    t0 = time.monotonic()
    res = {"cmd": cmd, "events": [], "errors": []}

    def ev(*a):
        res["events"].append([round(time.monotonic() - t0, 2), *a])

    def pump(timeout):
        r, _, _ = select.select([fd], [], [], timeout)
        if not r:
            return False
        try:
            data = os.read(fd, 65536)
        except OSError:
            return None
        if not data:
            return None
        raw.write(data)
        tail = bytes(buf[-16:]) + data
        buf.extend(data)
        for q, a in REPLIES:
            if q in tail:
                os.write(fd, a)
        return True

    def text(since=0):
        b = MOVE.sub(b" ", bytes(buf[since:]))   # cursor moves usually stand in for spaces
        return ANSI.sub(b"", b).decode("utf-8", "replace")

    alive = True
    for st in steps:
        op = st[0]
        if not alive and op not in ("rss",):
            res["errors"].append(f"process gone before {st}")
            break
        if op == "wait":
            rx, deadline = re.compile(st[1], re.S | re.I), time.monotonic() + st[2]
            ok = False
            while time.monotonic() < deadline:
                if rx.search(text(mark)):
                    ok = True
                    break
                if pump(0.2) is None:
                    alive = False
                    break
            ev("wait", st[1], ok)
            if not ok:
                res["errors"].append(f"timeout waiting for {st[1]!r}")
        elif op == "if":   # ["if", REGEX, TIMEOUT, TEXT]: if REGEX shows up within TIMEOUT, send TEXT
            rx, deadline = re.compile(st[1], re.S | re.I), time.monotonic() + st[2]
            while time.monotonic() < deadline and not rx.search(text(mark)):
                if pump(0.2) is None:
                    alive = False
                    break
            hit = bool(rx.search(text(mark)))
            if hit:   # TEXT may be a list: each item sent after a 0.8 s pause (menus need time to settle)
                for item in (st[3] if isinstance(st[3], list) else [st[3]]):
                    end = time.monotonic() + 0.8
                    while time.monotonic() < end:
                        pump(0.1)
                    os.write(fd, item.encode())
                mark = len(buf)
            ev("if", st[1], hit)
        elif op == "mark":
            mark = len(buf)
        elif op in ("send", "sendraw"):
            data = st[1].encode()
            if op == "sendraw":
                os.write(fd, data)
            else:
                for ch in data:
                    os.write(fd, bytes([ch]))
                    pump(0.03)
            ev(op, st[1][:40])
        elif op == "sleep":
            end = time.monotonic() + st[1]
            while time.monotonic() < end:
                if pump(min(0.2, max(0, end - time.monotonic()))) is None:
                    alive = False
                    break
        elif op == "quiet":
            end, last = time.monotonic() + st[2], time.monotonic()
            while time.monotonic() < end and time.monotonic() - last < st[1]:
                r = pump(0.2)
                if r is None:
                    alive = False
                    break
                if r:
                    last = time.monotonic()
            ev("quiet", round(time.monotonic() - last, 1))
        elif op == "rss":
            kb, procs = rss_kb(pid)
            ev("rss", st[1], kb, procs)
        elif op in ("stop", "cont"):
            sig = signal.SIGSTOP if op == "stop" else signal.SIGCONT
            for p in tree(pid):
                try:
                    os.kill(p, sig)
                except OSError:
                    pass
            ev(op)
    # cleanup: kill the whole tree
    procs = tree(pid)
    for p in procs:
        try:
            os.kill(p, signal.SIGCONT)
            os.kill(p, signal.SIGTERM)
        except OSError:
            pass
    time.sleep(1)
    for p in procs:
        try:
            os.kill(p, signal.SIGKILL)
        except OSError:
            pass
    try:
        os.waitpid(pid, 0)
    except OSError:
        pass
    raw.close()
    with open(prefix + ".txt", "w") as f:
        f.write(text())
    res["seconds"] = round(time.monotonic() - t0, 1)
    print(json.dumps(res, indent=1))


if __name__ == "__main__":
    main()
