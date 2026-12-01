"""Implementation of harborwatch.config.paths."""

def resolve(config, value):
    return config.parent / value
