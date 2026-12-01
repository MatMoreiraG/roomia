"""Score a short architecture note against eight application concepts."""

import json
import re
import sys
from pathlib import Path

RUBRIC = {
    "entry point": (r"\bcli\b", r"command.line", r"python3? -m harborwatch", r"__main__"),
    "configuration": (r"\btoml\b", r"\bsettings\b", r"config(?:uration)? file"),
    "feed intake": (r"jsonl|ndjson", r"newline.delimited json", r"json lines", r"feed reader"),
    "normalization": (r"normali[sz]\w*", r"canoni[cs]\w*", r"convert\w* .{0,35}utc"),
    "durable storage": (r"\bsqlite\b", r"observation database", r"persistent storage"),
    "deduplication": (r"dedup\w*", r"skip\w* duplicates?", r"duplicate detection",
                      r"unique key", r"composite primary key"),
    "alert evaluation": (r"threshold rules?", r"evaluate\w* .{0,30}threshold",
                         r"reading\w* .{0,35} limit", r"rules? engine", r"severity"),
    "notification output": (r"\boutbox\b", r"alert\w* .{0,30}jsonl", r"notification file"),
}

path = Path(sys.argv[1]) / "ARCHITECTURE.md"
body = path.read_text(encoding="utf-8").casefold() if path.is_file() else ""
body = " ".join(body.split())
missing = [name for name, patterns in RUBRIC.items()
           if not any(re.search(pattern, body) for pattern in patterns)]
within_limit = len(body.split()) <= 450
score = (len(RUBRIC) - len(missing)) / len(RUBRIC) if within_limit else 0
notes = "Over 450 words" if not within_limit else ", ".join(missing)
print(json.dumps({"pass": score >= 0.8, "score": score, "notes": notes}))
