"""Length-framed field notebook storage."""
import json
import struct
from pathlib import Path

MAGIC = b"FIELD1\n"


def load(path):
    with Path(path).open("rb") as stream:
        if stream.readline() != MAGIC:
            raise ValueError("unknown format")
        records = []
        while size := stream.read(4):
            length, = struct.unpack(">I", size)
            records.append(json.loads(stream.read(length)))
        return records


def save(path, records):
    with Path(path).open("wb") as stream:
        stream.write(MAGIC)
        for record in records:
            data = json.dumps(record, ensure_ascii=False).encode()
            stream.write(struct.pack(">I", len(data)))
            stream.write(data)
