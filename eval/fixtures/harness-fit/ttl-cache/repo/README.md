# ttlcache

A size-bounded cache. `Cache(max_items, ttl, clock)` keeps at most `max_items`
entries; each lives `ttl` seconds from the moment it was written. `clock()`
returns the current time in seconds.

- `get(key, default=None)`: the value, or `default` when the key is missing or
  expired. A hit makes the entry the most recently used one. Reading never
  extends its lifetime.
- `put(key, value)`: writes and restarts the lifetime. When the cache is full,
  expired entries make room first; only if there are none is the least recently
  used entry evicted. Overwriting an existing key never evicts another one.
- `len(cache)`: the number of live entries.
- `stats()`: `{"hits", "misses", "evictions", "expirations"}`. An entry counts
  as an expiration when it is dropped because its time was up, once, and never
  as an eviction.

An entry is expired when `clock() >= written + ttl`.
