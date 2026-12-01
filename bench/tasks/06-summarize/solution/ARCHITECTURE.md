# HarborWatch architecture

Operators run `python3 -m harborwatch <feed> --settings <file>`. The CLI loads
TOML settings for storage paths and alert thresholds, then invokes the refresh
job. Paths are relative to the settings file.

Refresh streams newline-delimited JSON observations. Normalization canonicalizes
station codes, converts timestamps to UTC and translates measurements into the
units used by the rules. The job inserts observations into SQLite, where the
station, measurement kind and UTC timestamp form the deduplication key.

Only new observations reach the threshold rules. A reading at or above its
limit produces an alert, with severity based on how far it exceeds the limit.
After the database transaction commits, the job appends alerts as JSON lines to
the notification outbox. The CLI prints counts of new observations, duplicates
and alerts.
