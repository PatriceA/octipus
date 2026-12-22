class Store:
    def __init__(self):
        self._values = {}
        self._counts = {}
        # One dict per open transaction: key -> its value before (None: absent).
        self._undo = []

    def get(self, key):
        return self._values.get(key)

    def _put(self, key, value):
        old = self._values.pop(key, None)
        if old is not None:
            self._counts[old] -= 1
        if value is not None:
            self._values[key] = value
            self._counts[value] = self._counts.get(value, 0) + 1

    def _remember(self, key):
        if self._undo:
            self._undo[-1].setdefault(key, self._values.get(key))

    def set(self, key, value):
        self._remember(key)
        self._put(key, value)

    def delete(self, key):
        if key not in self._values:
            return False
        self._remember(key)
        self._put(key, None)
        return True

    def count(self, value):
        return self._counts.get(value, 0)

    def keys(self):
        return sorted(self._values)

    @property
    def depth(self):
        return len(self._undo)

    def begin(self):
        self._undo.append({})

    def commit(self):
        done = self._undo.pop()
        if self._undo:
            for key, old in done.items():
                self._undo[-1].setdefault(key, old)

    def rollback(self):
        for key, old in self._undo.pop().items():
            self._put(key, old)

    def changes(self):
        before = {}
        for undo in self._undo:
            for key, old in undo.items():
                before.setdefault(key, old)
        return sorted(key for key, old in before.items() if self._values.get(key) != old)
