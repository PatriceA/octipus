class Conflict(Exception):
    pass


class EventStore:
    def __init__(self):
        self._streams = {}
        self._snapshots = {}

    def append(self, stream, events, expected):
        log = self._streams.setdefault(stream, [])
        for event in events:
            if len(log) < expected:
                raise Conflict(f"{stream} is at {len(log)}, not {expected}")
            log.append(event)
        return len(log)

    def read(self, stream, after=0):
        log = self._streams.get(stream, [])
        return [(number, event) for number, event in enumerate(log) if number >= after]

    def save_snapshot(self, stream, number, state):
        self._snapshots[stream] = (number, state)

    def snapshot(self, stream):
        """The newest `(number, state)`, or None."""
        return self._snapshots.get(stream)
