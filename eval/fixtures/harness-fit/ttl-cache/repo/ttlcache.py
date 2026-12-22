from collections import OrderedDict


class Cache:
    def __init__(self, max_items, ttl, clock):
        if max_items < 1:
            raise ValueError("max_items must be at least 1")
        self.max_items = max_items
        self.ttl = ttl
        self.clock = clock
        # key -> (value, expires), least recently used first
        self._entries = OrderedDict()
        self._stats = {"hits": 0, "misses": 0, "evictions": 0, "expirations": 0}

    def get(self, key, default=None):
        entry = self._entries.get(key)
        if entry is None:
            self._stats["misses"] += 1
            return default
        value, expires = entry
        if self.clock() > expires:
            self._stats["misses"] += 1
            return default
        self._stats["hits"] += 1
        self._entries[key] = (value, self.clock() + self.ttl)
        return value

    def put(self, key, value):
        while len(self._entries) >= self.max_items:
            self._entries.popitem(last=False)
            self._stats["evictions"] += 1
        self._entries[key] = (value, self.clock() + self.ttl)

    def __len__(self):
        return len(self._entries)

    def stats(self):
        return dict(self._stats)
