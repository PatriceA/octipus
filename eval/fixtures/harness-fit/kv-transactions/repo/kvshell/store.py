class Store:
    def __init__(self):
        self._values = {}
        self._counts = {}

    def get(self, key):
        return self._values.get(key)

    def set(self, key, value):
        self.delete(key)
        self._values[key] = value
        self._counts[value] = self._counts.get(value, 0) + 1

    def delete(self, key):
        if key not in self._values:
            return False
        self._counts[self._values.pop(key)] -= 1
        return True

    def count(self, value):
        return self._counts.get(value, 0)

    def keys(self):
        return sorted(self._values)
