"""Score distinct review findings by resulting file and line."""

import json
import re
import sys
from pathlib import Path

PLANTED = {("catalog.py", line) for line in (21, 31, 37, 45)}
LOCATION = re.compile(r"(?<![\w./-])(?:\./)?([\w./-]+\.py):(\d+)\b")
BULLET = re.compile(r"^\s*(?:[-*+] |\d+[.)] )")
review = Path(sys.argv[1]) / "REVIEW.md"
matched = set()
false_positives = 0
if review.is_file():
    for line in review.read_text(encoding="utf-8").splitlines():
        location = LOCATION.search(line)
        if location is None:
            if BULLET.match(line):
                false_positives += 1
            continue
        file, number = location.groups()
        candidates = [(abs(int(number) - planted), planted)
                      for path, planted in PLANTED if path == file and abs(int(number) - planted) <= 3]
        if candidates:
            matched.add((file, min(candidates)[1]))
        else:
            false_positives += 1

score = max(0, len(matched) * 0.25 - false_positives * 0.1)
print(json.dumps({"pass": score >= 0.75, "score": score,
                  "notes": f"{len(matched)}/4 findings, {false_positives} false positives"}))
