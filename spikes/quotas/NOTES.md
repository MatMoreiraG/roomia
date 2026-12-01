# Quota reader spike

- Codex scans session rollouts by descending mtime and takes the last nested
  rate-limit object from the first matching file. Age comes from its event.
  An elapsed reset makes that window exact-but-stale and flags the displayed 0%.
- Claude reads the last rate-limit event across supplied files in argument
  order, or uses the probe cache by default. Utilization is a fraction.
  Age comes from written_at, with file mtime as a fallback. An elapsed
  reset marks the saved reading exact-but-stale. The live probe was left unrun.
- AGY totals token counters in a seven-day window aligned to the known UTC
  reset anchor. Missing timestamps use file mtime. Age is measured from the
  latest counted record. Both percentages are estimates. If input includes
  cache reads, the second estimate subtracts them. If input already excludes
  them, use the main estimate. The real exhaustion signal is the AGY 429
  “Individual quota reached” error with its reset countdown.
- Malformed lines and unreadable files are skipped. Missing data is flagged.
  AGY totals can undercount missing transcripts. The Claude probe reports
  launch, timeout, missing-event, or cache-write failures.

## Default table

Used and remaining percentages in window order, followed by AGY's cache
read count and alternate used percentage. Claude's cache had no reading.

```text
16.00 84.00
3.00 97.00
96.90 3.10 833462 51.89
```

## Codex JSON and Claude file

Codex used, remaining, reset epoch. Claude used, remaining, reset epoch, raw.
```text
16.0 84.0 1796117390
3.0 97.0 1796704190
4.00 96.00 1796120400 0.04
50.00 50.00 1796457600 0.5
```
