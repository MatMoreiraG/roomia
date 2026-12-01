# Quota reader spike

Codex checks rollouts newest by mtime and takes the last nested rate-limit object in the first match. Age comes from the event. An elapsed reset shows 0% and marks the exact value stale.

Claude takes the last rate-limit event across files in argument order, or reads the probe cache. Utilization is a fraction. Age uses `written_at` or file mtime. Elapsed resets mark the reading stale. The live probe was left unrun here. It reports launch, timeout, missing-event and cache-write failures.

agy counts tokens in a seven-day window aligned to the UTC reset anchor. Missing timestamps use mtime. Age comes from the latest counted record. Both percentages are estimates. The second subtracts cache reads and only applies if input includes them. A 429 "Individual quota reached" gives exhaustion and a reset countdown.

Malformed lines and unreadable files are skipped. Missing data is flagged. Missing agy transcripts can lower the total.

## Sample output

Used and remaining percentages by window, then agy's cache read count and alternate estimate. The Claude cache was empty.

```text
16.00 84.00
3.00 97.00
96.90 3.10 833462 51.89
```

Codex JSON sample, then Claude file sample. Columns are used, remaining and reset epoch. Claude adds raw utilization.

```text
16.0 84.0 1796117390
3.0 97.0 1796704190
4.00 96.00 1796120400 0.04
50.00 50.00 1796457600 0.5
```
