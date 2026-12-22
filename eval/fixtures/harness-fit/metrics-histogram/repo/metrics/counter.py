class Counter:
    kind = "counter"

    def __init__(self, name, help, labels):
        self.name = name
        self.help = help
        self.label_names = tuple(labels)
        self._children = {}

    def labels(self, **labels):
        if set(labels) != set(self.label_names):
            raise ValueError(f"{self.name} has the labels {self.label_names}")
        key = tuple(str(labels[name]) for name in self.label_names)
        return self._children.setdefault(key, Child())

    def inc(self, amount=1):
        self.labels().inc(amount)

    def samples(self):
        for key in sorted(self._children):
            yield self.name, list(zip(self.label_names, key)), self._children[key].value


class Child:
    def __init__(self):
        self.value = 0

    def inc(self, amount=1):
        if amount < 0:
            raise ValueError("a counter only goes up")
        self.value += amount
