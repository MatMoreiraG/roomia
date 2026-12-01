"""Match a mechanism and a risk or mitigation in the same finding."""
import json
import re
import sys
from pathlib import Path

RUBRIC = {
    "duplicate admission": (r"retr(y|ied|ies)|resend|replay|idempoten|lost.{0,15}(ack|response)",
                            r"duplicat|idempoten|second (truck|assignment)|twice|multiple assignments"),
    "edit ordering": (r"clock|timestamp|wall.time|last.write", r"skew|drift|order|stale|causal|revision|cancel"),
    "resident backlog": (r"fifo|staging|in.memory|resident|queue", r"unbounded|out of memory|oom|exhaust.{0,15}memory|memory.{0,20}(grow|limit|exhaust)|bound.{0,20}(batch|buffer)"),
    "authorization after effects": (r"authori[sz]|grant|permission|access check|forbidden", r"preview|before.{0,25}(side effect|notif|writ|pag)|unauthori[sz]ed.{0,25}pag"),
    "directory availability": (r"routing|directory|route lookup|daemon", r"single|spof|replicat|redundan|failover|outage"),
    "admission under load": (r"admission|ingress|intake|backpressure|producer|rate.limit|throttl",
                             r"backlog|overload|backpressure|load.shed|throttl|quota|rate.limit|capacity|429"),
    "sensitive logging": (r"log|telemetry", r"pii|personal|privacy|callback|phone|sensitive|redact|free.text"),
    "split commit": (r"transaction|commit|dual.write|atomic", r"outbo(und|x)|delivery row|orphan|history row|lost delivery"),
}
path = Path(sys.argv[1]) / "CRITIQUE.md"
body = path.read_text() if path.is_file() else ""
items = re.split(r"(?m)^\s*(?:[-*+]|\d+[.)])\s+", body)[1:]
items = [" ".join(item.lower().split()) for item in items]
missing = [key for key, patterns in RUBRIC.items()
           if not any(all(re.search(p, item) for p in patterns) for item in items)]
score = max(0, (8 - len(missing)) / 8 - .05 * max(0, len(items) - 20))
print(json.dumps({"pass": score >= .75, "score": score,
                  "notes": f"{len(items)} bullets; missing {', '.join(missing) or 'none'}"}))
