"""Implementation of harborwatch.observations.identity."""

def identity(observation):
    return observation.station, observation.kind, observation.recorded_at.isoformat()
