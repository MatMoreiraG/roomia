"""Run behavioral graders against the supplied copy and report the v1 JSON contract."""

import json
import sys
from pathlib import Path


def grade(check):
    work = Path(sys.argv[1]).resolve()
    sys.path.insert(0, str(work))
    try:
        notes = check(work) or "All checks passed"
    except Exception as error:
        print(json.dumps({"pass": False, "score": 0, "notes": f"{type(error).__name__}: {error}"}))
    else:
        print(json.dumps({"pass": True, "score": 1, "notes": notes}))
