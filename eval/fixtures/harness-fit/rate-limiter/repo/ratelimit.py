class Limiter:
    def __init__(self, rate, burst, clock):
        self.rate = rate
        self.burst = burst
        self.clock = clock
        # client -> [tokens, last refill]
        self._buckets = {}

    def _refill(self, client):
        now = self.clock()
        bucket = self._buckets.setdefault(client, [self.burst, now])
        bucket[0] += int((now - bucket[1]) * self.rate)
        bucket[1] = now
        return bucket

    def allow(self, client, cost=1):
        bucket = self._refill(client)
        bucket[0] = min(self.burst, bucket[0] - cost)
        return bucket[0] >= 0

    def wait(self, client, cost=1):
        bucket = self._refill(client)
        return (cost - bucket[0]) / self.rate

    def prune(self):
        full = [c for c, (tokens, _) in self._buckets.items() if tokens >= self.burst]
        for client in full:
            del self._buckets[client]
        return len(full)
