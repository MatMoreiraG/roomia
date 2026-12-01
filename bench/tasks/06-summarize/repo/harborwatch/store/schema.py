"""Implementation of harborwatch.store.schema."""

SCHEMA = '''
CREATE TABLE IF NOT EXISTS observations (
    station TEXT NOT NULL,
    kind TEXT NOT NULL,
    recorded_at TEXT NOT NULL,
    value REAL NOT NULL,
    PRIMARY KEY (station, kind, recorded_at)
);
'''
