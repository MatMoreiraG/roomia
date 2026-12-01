"""Implementation of harborwatch.store.sql."""

INSERT = '''
INSERT INTO observations (station, kind, recorded_at, value) VALUES (?, ?, ?, ?)
ON CONFLICT (station, kind, recorded_at) DO NOTHING
'''
