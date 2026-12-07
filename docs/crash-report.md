# roomia-app crash report

roomia-app leaves evidence when it dies. All files are in `~/.local/state/roomia/`
(or `$XDG_STATE_HOME/roomia/`).

| File | What it is |
|---|---|
| `crashes/<timestamp>-panic.md` | Written by the panic hook. Newest 20 are kept. |
| `crashes/<timestamp>-stale.md` | Written at the next start when the previous run left its marker behind (killed, power loss, fatal signal). |
| `crashes/<timestamp>-signal.md` | Written by the SIGSEGV/SIGBUS/SIGABRT handler: signal name and the heartbeat file path only. |
| `app-run.json` | Run marker (pid, start time, version). Removed on a clean exit. |
| `app-heartbeat.json` | Rewritten every 5 s: RSS, uptime, last event. |
| `app.log`, `app.log.1` | stderr of the app; rotated at 5 MB. |

## Template (panic and stale reports)

```markdown
# roomia-app crash report: panic

- When: <local time, RFC 3339>
- Message: <panic message>
- Location: <file:line:column>
- Thread: <thread name>
- App step: <last event>
- Version: <app version>
- Uptime: <seconds> s
- Room: <selected room path>
- Load average: <1, 5, 15 min>
- RSS: <KiB>
- Memory available: <KiB>

## Backtrace
<forced backtrace>

## Last 50 events
- +<ms since start> ms: <event>
```

## Checklist

1. Open the newest file in `~/.local/state/roomia/crashes/`.
2. If it is a `-signal.md` or `-stale.md` file, also open `app-heartbeat.json` and the end of `app.log`.
3. Remove personal data before sharing: home folder and user name in paths (replace with `~`),
   room and project names, job text, tokens and account names.
4. Open a GitHub issue and paste the cleaned report in a code block. Add what you were doing and
   the roomia version.
5. Never paste the whole `app.log`, settings files, or job replies.

## Limits

- The signal handler only writes a fixed message and the heartbeat path; the backtrace and events
  are not available there. Read `app-heartbeat.json` for the last event and memory use.
- Its alternate stack covers the main thread only; a stack overflow on another thread may leave no
  file (the next start still writes a `-stale.md` report).
- A kill with SIGKILL or a power loss gives only the `-stale.md` report with the last heartbeat
  (up to 5 s old).
