from .render import number


class Metric:
    def __init__(self, name, help, labels):
        self.name = name
        self.help = help
        self.label_names = tuple(labels)
        self._children = {}

    def new_child(self):
        return self.child()

    def labels(self, **labels):
        if set(labels) != set(self.label_names):
            raise ValueError(f"{self.name} has the labels {self.label_names}")
        key = tuple(str(labels[name]) for name in self.label_names)
        if key not in self._children:
            self._children[key] = self.new_child()
        return self._children[key]

    def samples(self):
        for key in sorted(self._children):
            yield from self.child_samples(list(zip(self.label_names, key)), self._children[key])

    def child_samples(self, labels, child):
        yield self.name, labels, child.value


class Child:
    def __init__(self):
        self.value = 0

    def inc(self, amount=1):
        if amount < 0:
            raise ValueError("a counter only goes up")
        self.value += amount


class GaugeChild:
    def __init__(self):
        self.value = 0

    def set(self, value):
        self.value = value

    def inc(self, amount=1):
        self.value += amount

    def dec(self, amount=1):
        self.value -= amount


class HistogramChild:
    def __init__(self, buckets):
        self.counts = {limit: 0 for limit in buckets}
        self.sum = 0
        self.count = 0

    def observe(self, value):
        self.sum += value
        self.count += 1
        for limit in self.counts:
            if value <= limit:
                self.counts[limit] += 1


class Counter(Metric):
    kind = "counter"
    child = Child

    def inc(self, amount=1):
        self.labels().inc(amount)


class Gauge(Metric):
    kind = "gauge"
    child = GaugeChild

    def set(self, value):
        self.labels().set(value)

    def inc(self, amount=1):
        self.labels().inc(amount)

    def dec(self, amount=1):
        self.labels().dec(amount)


class Histogram(Metric):
    kind = "histogram"

    def __init__(self, name, help, labels, buckets):
        super().__init__(name, help, labels)
        self.buckets = list(buckets)
        if not self.buckets or any(a >= b for a, b in zip(self.buckets, self.buckets[1:])):
            raise ValueError("buckets must rise")
        if "le" in self.label_names:
            raise ValueError("le is the bucket's label")

    def new_child(self):
        return HistogramChild(self.buckets)

    def observe(self, value):
        self.labels().observe(value)

    def child_samples(self, labels, child):
        for limit, count in child.counts.items():
            yield f"{self.name}_bucket", labels + [("le", number(limit))], count
        yield f"{self.name}_bucket", labels + [("le", "+Inf")], child.count
        yield f"{self.name}_sum", labels, child.sum
        yield f"{self.name}_count", labels, child.count
