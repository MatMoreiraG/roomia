"""Read both field archive formats and atomically publish checksummed archives."""
import hashlib
import json
import os
import sys
import tempfile
from pathlib import Path

V1 = b"FIELD1\n"
V2 = b"FIELD2\n"


def _invalid_number(token):
    raise ValueError(f"invalid JSON number {token}")


def _json(data):
    return json.loads(data.decode("utf-8"), parse_constant=_invalid_number)


def _decode(data):
    if data.startswith(V1):
        records = []
        cursor = len(V1)
        while cursor < len(data):
            if cursor + 4 > len(data):
                raise ValueError("partial length")
            length = int.from_bytes(data[cursor:cursor + 4], "big")
            cursor += 4
            end = cursor + length
            if end > len(data):
                raise ValueError("partial frame")
            records.append(_json(data[cursor:end]))
            cursor = end
    elif data.startswith(V2):
        digest, separator, payload = data[len(V2):].partition(b"\n")
        if not separator or hashlib.sha256(payload).hexdigest().encode() != digest:
            raise ValueError("invalid checksum")
        records = _json(payload)
    else:
        raise ValueError("unknown header")
    if not isinstance(records, list) or not all(isinstance(item, dict) for item in records):
        raise ValueError("expected a list of objects")
    return records


def load(path):
    return _decode(Path(path).read_bytes())


def save(path, records):
    payload = json.dumps(records, ensure_ascii=False, allow_nan=False).encode()
    digest = hashlib.sha256(payload).hexdigest().encode()
    stream = tempfile.NamedTemporaryFile(dir=Path(path).parent, delete=False)
    temporary = Path(stream.name)
    try:
        with stream:
            stream.write(V2 + digest + b"\n" + payload)
        os.replace(temporary, path)
    finally:
        temporary.unlink(missing_ok=True)


def migrate(paths):
    status = 0
    for path in paths:
        try:
            raw = Path(path).read_bytes()
            records = _decode(raw)
            if raw.startswith(V1):
                save(path, records)
        except (ValueError, OSError) as error:
            print(f"{path}: {error}", file=sys.stderr)
            status = 1
    return status


if __name__ == "__main__":
    if len(sys.argv) < 3 or sys.argv[1] != "migrate":
        sys.exit("usage: python -m ledger migrate PATH [PATH ...]")
    sys.exit(migrate(sys.argv[2:]))
