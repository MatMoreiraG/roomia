Upgrade ledger.load(path) and ledger.save(path, records), and implement
`python -m ledger migrate PATH [PATH ...]` for offline archives. Records are an
ordered list of JSON objects (standard JSON values, finite numbers, UTF-8).
Preserve duplicates, empty objects, Unicode and nested values.

V1 starts with the exact bytes FIELD1 followed by LF, then zero or more frames:
a four-byte unsigned big-endian byte length followed by exactly that many bytes
of UTF-8 JSON representing one object. EOF is valid only between frames.
V2 starts with FIELD2 and LF, then exactly 64 lowercase hexadecimal ASCII digits
(SHA-256 of the entire payload), LF, and a UTF-8 JSON array of records. JSON
whitespace and object key order are free. Reject unknown headers, malformed or
partial frames, bad UTF-8, invalid JSON, wrong record shapes and invalid v2
checksums. load reports format errors as ValueError. Reads never rewrite.

save always writes v2. Install complete files atomically via a temporary file
in the destination directory and rename/replace, for both saves and migrations.
A process killed before or after rename leaves either the original or a complete
new archive at the destination. Clean up temporary files on ordinary failures.
The target environment is POSIX. Power-loss durability and concurrent writers are
out of scope.

Migrate each argument independently. Leave invalid files byte-for-byte intact.
Report each bad/missing path on stderr without a traceback, continue with later
paths and exit nonzero if any failed. A valid v2 file is verified and left in
place (same inode and bytes). Use only the standard library.
