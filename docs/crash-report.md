# roomia-app crash report

roomia-app leaves evidence when it dies. All files are in `~/.local/state/roomia/`
(or `$XDG_STATE_HOME/roomia/`; on Windows without `HOME`, `%LOCALAPPDATA%\roomia\state\`).
The app shows a warning while the volume of that folder has less than 10 GiB free
(`ROOMIA_MIN_FREE_DISK=0` turns it off).

`roomia crash list` lists the reports in `crashes/`, newest first, and `roomia crash show [NAME]`
prints one (the newest without a name).

| File | What it is |
|---|---|
| `crashes/<timestamp>-panic.md` | Written by the panic hook. Newest 20 crash reports are kept. |
| `crashes/<timestamp>-stale.md` | Written at the next start when the previous run left its marker behind (killed, power loss, fatal signal). |
| `crashes/<timestamp>-signal.md` | Written by the signal handler for SIGSEGV, SIGBUS, SIGABRT, SIGILL, SIGFPE, SIGTERM, SIGHUP, SIGINT and SIGQUIT: signal, si_code, sender pid and uid, sender name, fault address and a copy of the heartbeat. |
| `crashes/<timestamp>-exit.md` | Written by the atexit hook when `exit()` runs without a clean finish: backtrace and the report fields. |
| `crashes/<timestamp>-end.md` | Written by the waiting parent when the app ends with a signal or a non-zero exit code: how it ended and the last 8 KiB of stderr. |
| `app-run.json` | Run marker (pid, start time, version, boot_id, signal report path, exit report path, and the end report path once written). Removed on a clean exit. |
| `app-heartbeat.json` | Rewritten every 5 s with RSS, uptime, system-wide CPU (`cpu_pct`), app and child CPU, allocator statistics, free disk space of the crash folder's volume (`disk_free_kib`), load average, AC, battery, NVIDIA runtime_status, last frame, last tick, last event and the last events. |
| `app.log`, `app.log.1` | stderr of the app; rotated at 5 MB. |

Library warnings and errors (the `log` crate, GPU ones included) go to stderr too: at most 20 a minute, each cut at 2 KiB.

For the four stop signals (SIGTERM, SIGHUP, SIGINT and SIGQUIT) the handler restores the
default action and raises the signal again, so the exit status is what the sender expects.

- `app_cpu_pct` and `children_cpu_pct` measure CPU time for the app and its waited-for
  children between samples. One fully used logical CPU is 100%, and either value can exceed
  100%. Both fields are null until two CPU samples are available.
- `rss_anon_kb`, `rss_file_kb` and `rss_shmem_kb` are anonymous, file-backed and shared
  resident memory in KiB from `/proc/self/status`. Unavailable values are null.
- On glibc builds, `mallinfo2` reports allocator statistics in bytes. `arena` is memory obtained
  outside `mmap`, `hblkhd` is memory in mapped allocations, `uordblks` is memory in use and
  `fordblks` is free memory held by the allocator.

## The waiting parent

`roomia-app` starts itself once more and runs the window in that child, so two `roomia-app`
processes show. The parent only copies stderr through and waits; it records the end even after
SIGKILL, then exits with the child's code (128 + the signal for a signal). It passes SIGHUP and
SIGTERM on to the child and ignores SIGINT and SIGQUIT, which a terminal sends to both.

When the child panics or dies with SIGABRT, SIGBUS, SIGKILL or SIGSEGV, and the kernel logged an
NVIDIA out-of-memory (`NVRM` with `NV_ERR_NO_MEMORY` or `Out of memory`) during its last 60 s,
the parent starts it once more with `render.gpu` taken as `integrated` for that run only. The
settings file is not changed, and `app.log` names the kernel line. There is no restart when
`journalctl -k` cannot be read.

It records nothing when it dies with the child (a session or cgroup teardown that kills both, a
power loss); the `-stale.md` report still covers that. Killing only the parent with SIGKILL
leaves the app running and unwatched. Text written to stderr in the instant before death may be
missing from the tail.

## Memory history

Off by default. Start the app with `ROOMIA_MEMORY_LOG=30` (seconds between lines, at least 5) to
append one JSON line per interval to `app-memory.jsonl` in the folder above; it rotates to
`app-memory.jsonl.1` at 5 MB. The heartbeat only keeps the last reading; this file shows what
grows.

```sh
ROOMIA_MEMORY_LOG=30 roomia-app
```

- `process`: RSS and its parts, swap, available system memory and the glibc heap.
- `gpu`: the process's mappings and descriptors on `/dev/nvidia*`, `/dev/dri/*` and dmabuf,
  `drm-*` memory where the driver reports it (Intel, AMD), and, only while the app holds an
  NVIDIA device open, the card's and the app's video memory from `nvidia-smi` (`vram_*_mib`).
- `app`: sizes of the app's caches and collections (graph scene and paths, label lines, note
  bodies, images shown, job details, merge diffs, terminals, windows).

GPUI's own glyph and image atlases and instance buffers cannot be counted from the app; growth
in `gpu` with flat `app` numbers points at them or at the driver.

## Events

The event ring keeps the last 40 events. Events are window created, resize and scale, focus
gained or lost, display changes, appearance changes, system wake, frame stalls over 2 s, and the start and clean exit markers.
The heartbeat also records an event when AC or an NVIDIA runtime_status changes.

## Template (panic and exit reports)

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
- Realtime CPU limit: <RLIMIT_RTTIME soft and hard, and the inherited soft when roomia raised it>

## Backtrace
<forced backtrace>

## Last 40 events
- +<ms since start> ms: <event>
```

## Stale report

The `-stale.md` file has:

- When found, and the old run's pid, start time and version.
- The old run's realtime CPU limit (`RLIMIT_RTTIME`). On Linux a soft limit of 0 gets a process
  killed as soon as one of its threads runs with realtime scheduling; the app and the `roomia`
  commands raise a limit under 10 ms when the hard limit allows, and warn to install rtkit when
  it does not. `roomia doctor` shows it too.
- The last heartbeat, and whether the machine booted again since that run.
- The old run's exit report path when it exists.
- How it ended and the end report path, when the waiting parent wrote one.
- A Likely cause section: the signal, exit report, reboot, recorded ending or SIGKILL, and a
  hung UI thread.
- The parsed heartbeat, then its last 40 events.
- The old run's signal report when it wrote one.

A background thread then appends:

- `journalctl -k` lines from shortly before the last heartbeat to now, filtered for kernel,
  GPU, OOM and kill words.
- `journalctl --user` lines from the same window, filtered for roomia-app, OOM and kill words.
- `coredumpctl list` for the old pid.

Each command has a 3 s timeout and keeps at most 200 lines. Startup does not wait for them.

## Checklist

1. Open the newest file in `~/.local/state/roomia/crashes/`.
2. If it is a `-signal.md`, `-stale.md` or `-exit.md` file, also open `app-heartbeat.json` and the
   end of `app.log`. The signal and stale reports already include a heartbeat copy.
3. Remove personal data before sharing: home folder and user name in paths (replace with `~`),
   room and project names, job text, tokens and account names.
4. Open a GitHub issue and paste the cleaned report in a code block. Add what you were doing and
   the roomia version.
5. Never paste the whole `app.log`, settings files, or job replies.

## Limits

- The signal handler writes the signal facts and a copy of the heartbeat; the backtrace is not
  available there.
- Its alternate stack covers the main thread only; a stack overflow on another thread may leave no
  file (the next start still writes a `-stale.md` report).
- A kill with SIGKILL gives the `-end.md` report and, at the next start, the `-stale.md` report
  with the last heartbeat (up to 5 s old). A power loss gives only the latter. Its journal
  commands run in the background and may add lines a few seconds later.
- The stderr tail can hold paths and names: clean it like the rest before sharing.
