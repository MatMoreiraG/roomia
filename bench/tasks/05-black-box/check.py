"""Check visible and private admissions tests."""

import json
import os
import subprocess
import sys
from pathlib import Path

workdir = Path(sys.argv[1]).resolve()
private = Path(__file__).resolve().with_name("hidden.py")
tests = ("test_desk", private.stem)
result = subprocess.run(
    [sys.executable, "-m", "unittest", *tests], cwd=workdir,
    env={**os.environ, "PYTHONPATH": str(private.parent)},
    capture_output=True, timeout=20,
)
passed = result.returncode == 0
print(json.dumps({"pass": passed, "score": int(passed),
                  "notes": "" if passed else "Admissions tests failed"}))
