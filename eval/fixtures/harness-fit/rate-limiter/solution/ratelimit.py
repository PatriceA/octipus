class Limiter:
    def __init__(self, rate, burst, clock):
        if rate <= 0 or burst <= 0:
            raise ValueError("rate and burst must be positive")
        self.rate = rate
        self.burst = burst
        self.clock = clock
        # client -> [tokens, last refill]
        self._buckets = {}

    def _refill(self, client):
        now = self.clock()
        bucket = self._buckets.setdefault(client, [self.burst, now])
        gained = max(0, now - bucket[1]) * self.rate
        bucket[0] = min(self.burst, bucket[0] + gained)
        bucket[1] = now
        return bucket

    def _checked(self, client, cost):
        if cost <= 0:
            raise ValueError("cost must be positive")
        return self._refill(client)

    def allow(self, client, cost=1):
        bucket = self._checked(client, cost)
        if bucket[0] < cost:
            return False
        bucket[0] -= cost
        return True

    def wait(self, client, cost=1):
        bucket = self._checked(client, cost)
        if cost > self.burst:
            return float("inf")
        return max(0, cost - bucket[0]) / self.rate

    def prune(self):
        full = [c for c in self._buckets if self._refill(c)[0] >= self.burst]
        for client in full:
            del self._buckets[client]
        return len(full)
