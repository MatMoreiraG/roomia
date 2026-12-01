import hashlib
import json
import os
import subprocess
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[2]))
from v2_checks import grade


def envelope(payload):
    return b"FIELD2\n" + hashlib.sha256(payload).hexdigest().encode() + b"\n" + payload


def frame(payload):
    return len(payload).to_bytes(4, "big") + payload


def check(work):
    import ledger

    folder = work / "archives"
    folder.mkdir()
    old = b"FIELD1\n"
    records = [{"id": "Å", "reading": 0}, {"id": "Å", "notes": ["snow", "line\nbreak"]}, {}]
    source = (work / "fixtures/field.v1").read_bytes()
    target = folder / "field"
    target.write_bytes(source)
    assert ledger.load(target) == records and target.read_bytes() == source
    broken = [b"", b"FIELD3\n", old + b"\0", old + frame(b"{}")[:-1],
              old + b"\0\0\0\x05{}", old + frame(b'{"a":"\xff"}'),
              old + frame(b"[]"), old + frame(b"{"), old + frame(b'{"n": NaN}'),
              envelope(b"{}"), envelope(b"[1]"), envelope(b"["), envelope(b"[]") + b" "]
    paths = []
    for i, data in enumerate(broken):
        path = folder / f"bad-{i}.arc"
        paths.append(path)
        path.write_bytes(data)
        try:
            ledger.load(path)
        except ValueError:
            pass
        else:
            raise AssertionError(f"accepted {path.name}")

    def cli(*args):
        return subprocess.run([sys.executable, "-m", "ledger", "migrate", *args],
                              cwd=work, capture_output=True, text=True, timeout=5)

    missing = folder / "missing.arc"
    empty = folder / "empty"
    empty.write_bytes((work / "fixtures/empty.v1").read_bytes())
    snapshot = folder / "snapshot"
    os.link(target, snapshot)
    result = cli(*paths, missing, target, empty)
    assert result.returncode and "Traceback" not in result.stderr
    assert all(p.name in result.stderr for p in [*paths, missing])
    assert [p.read_bytes() for p in paths] == broken and snapshot.read_bytes() == source
    for path, expected in ((target, records), (empty, [])):
        raw = path.read_bytes()
        header, _, payload = raw.split(b"\n", 2)
        assert header == b"FIELD2" and envelope(payload) == raw
        assert json.loads(payload.decode()) == ledger.load(path) == expected
        inode = path.stat().st_ino
        assert cli(path, path).returncode == 0
        assert path.stat().st_ino == inode and path.read_bytes() == raw

    # Kill a fresh writer at its publish syscall. Keep an old link to detect in-place writes.
    for operation in ("save", "migrate"):
        target.write_bytes(source)
        script = """
import os, runpy, sys
from pathlib import Path
import ledger
target = Path(sys.argv[1])
def interrupt(event, args):
    if event == "os.rename" and Path(os.fsdecode(args[1])).name == target.name:
        os._exit(71)
sys.addaudithook(interrupt)
if sys.argv[2] == "save":
    ledger.save(target, [{"new": 7}])
else:
    sys.argv = ["ledger", "migrate", str(target)]
    runpy.run_module("ledger", run_name="__main__")
"""
        proc = subprocess.run([sys.executable, "-c", script, target, operation], cwd=work, timeout=5)
        # Implementations using a different atomic rename API may bypass Python audit hooks.
        if proc.returncode == 71:
            assert target.read_bytes() == source
        else:
            assert proc.returncode == 0 and ledger.load(target) == (
                records if operation == "migrate" else [{"new": 7}])
    link = folder / "before-save"
    os.link(target, link)
    before = link.read_bytes()
    updated = records + [{"updated": True}]
    ledger.save(target, updated)
    assert link.read_bytes() == before and link.stat().st_ino != target.stat().st_ino
    assert target.read_bytes().startswith(b"FIELD2\n") and ledger.load(target) == updated
    directory = folder / "occupied"
    directory.mkdir()
    before = set(folder.iterdir())
    try:
        ledger.save(directory, [])
    except OSError:
        pass
    assert before == set(folder.iterdir()), "temporary file leaked on publish failure"


grade(check)
