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

    def _drop_expired(self):
        now = self.clock()
        for key in [k for k, (_, expires) in self._entries.items() if now >= expires]:
            del self._entries[key]
            self._stats["expirations"] += 1

    def get(self, key, default=None):
        self._drop_expired()
        if key not in self._entries:
            self._stats["misses"] += 1
            return default
        self._stats["hits"] += 1
        self._entries.move_to_end(key)
        return self._entries[key][0]

    def put(self, key, value):
        self._drop_expired()
        if key not in self._entries and len(self._entries) >= self.max_items:
            self._entries.popitem(last=False)
            self._stats["evictions"] += 1
        self._entries[key] = (value, self.clock() + self.ttl)
        self._entries.move_to_end(key)

    def __len__(self):
        self._drop_expired()
        return len(self._entries)

    def stats(self):
        return dict(self._stats)
