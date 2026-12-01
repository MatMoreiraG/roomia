"""Implementation of harborwatch.observations.station."""

def normalize_station(text):
    station = text.strip().upper()
    if not station:
        raise ValueError("Station code is required")
    return station
