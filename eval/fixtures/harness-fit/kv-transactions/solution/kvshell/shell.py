from .store import Store

# command -> (number of arguments, usage)
COMMANDS = {
    "SET": (2, "SET key value"),
    "GET": (1, "GET key"),
    "DEL": (1, "DEL key"),
    "COUNT": (1, "COUNT value"),
    "KEYS": (0, "KEYS"),
    "BEGIN": (0, "BEGIN"),
    "COMMIT": (0, "COMMIT"),
    "ROLLBACK": (0, "ROLLBACK"),
    "DEPTH": (0, "DEPTH"),
    "CHANGES": (0, "CHANGES"),
}


class Shell:
    def __init__(self):
        self._store = Store()

    def run(self, line):
        name, _, rest = line.strip().partition(" ")
        name = name.upper()
        if name not in COMMANDS:
            return "ERR unknown command"
        wanted, usage = COMMANDS[name]
        # SET and COUNT take the rest of the line as their last argument.
        words = rest.split(None, wanted - 1) if name in ("SET", "COUNT") else rest.split()
        if len(words) != wanted:
            return f"ERR usage: {usage}"
        return getattr(self, "_" + name.lower())(*words)

    def _set(self, key, value):
        self._store.set(key, value)
        return "OK"

    def _get(self, key):
        value = self._store.get(key)
        return "(nil)" if value is None else value

    def _del(self, key):
        return "1" if self._store.delete(key) else "0"

    def _count(self, value):
        return str(self._store.count(value))

    def _keys(self):
        return " ".join(self._store.keys()) or "(empty)"

    def _begin(self):
        self._store.begin()
        return "OK"

    def _close(self, how):
        if not self._store.depth:
            return "ERR no transaction"
        how()
        return "OK"

    def _commit(self):
        return self._close(self._store.commit)

    def _rollback(self):
        return self._close(self._store.rollback)

    def _depth(self):
        return str(self._store.depth)

    def _changes(self):
        return " ".join(self._store.changes()) or "(empty)"
