"""Implementation of harborwatch.notify.outbox."""

import json

from .payload import payload


def append(path, alerts):
    if not alerts:
        return
    with path.open("a", encoding="utf-8") as stream:
        for alert in alerts:
            stream.write(json.dumps(payload(alert)) + "\n")
