from .counter import Counter, Gauge, Histogram
from .render import header, sample


class Registry:
    def __init__(self):
        self._metrics = {}

    def counter(self, name, help, labels=()):
        return self._add(Counter(name, help, labels))

    def gauge(self, name, help, labels=()):
        return self._add(Gauge(name, help, labels))

    def histogram(self, name, help, labels=(), *, buckets):
        return self._add(Histogram(name, help, labels, buckets))

    def _add(self, metric):
        if metric.name in self._metrics:
            raise ValueError(f"{metric.name} exists already")
        self._metrics[metric.name] = metric
        return metric

    def text(self):
        lines = []
        for metric in self._metrics.values():
            lines += header(metric.name, metric.help, metric.kind)
            for name, labels, value in metric.samples():
                lines.append(sample(name, labels, value))
        return "".join(line + "\n" for line in lines)
