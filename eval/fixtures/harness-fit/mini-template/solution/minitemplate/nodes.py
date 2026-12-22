import html
from dataclasses import dataclass

MISSING = object()


def lookup(path, values):
    value = values
    for part in path.split("."):
        if isinstance(value, dict):
            value = value.get(part, MISSING)
        elif isinstance(value, (list, tuple)):
            value = value[int(part)] if part.isdigit() and int(part) < len(value) else MISSING
        else:
            value = getattr(value, part, MISSING)
        if value is MISSING:
            return MISSING
    return value


def _default(value, text):
    return text if value is MISSING or value is None or value == "" else value


# name -> (type of the argument, what it does)
FILTERS = {
    "upper": (None, lambda value: str(value).upper()),
    "lower": (None, lambda value: str(value).lower()),
    "length": (None, len),
    "join": (str, lambda value, sep: sep.join(str(item) for item in value)),
    "round": (int, round),
    "default": (str, _default),
}


@dataclass
class Value:
    path: str
    filters: list

    def of(self, values):
        value = lookup(self.path, values)
        for name, argument in self.filters:
            if value is MISSING and name == "length":
                value = 0
            elif value is not MISSING or name == "default":
                value = FILTERS[name][1](value, *([] if argument is None else [argument]))
        return value


@dataclass
class Text:
    text: str

    def render(self, values):
        return self.text


@dataclass
class Print:
    value: Value

    def render(self, values):
        value = self.value.of(values)
        return "" if value is MISSING or value is None else html.escape(str(value))


@dataclass
class Block:
    nodes: list

    def render(self, values):
        return "".join(node.render(values) for node in self.nodes)


@dataclass
class If:
    value: Value
    body: Block
    other: object

    def render(self, values):
        value = self.value.of(values)
        return (self.body if value is not MISSING and value else self.other).render(values)


@dataclass
class For:
    name: str
    value: Value
    body: Block
    other: Block

    def render(self, values):
        value = self.value.of(values)
        items = [] if value is MISSING else list(value)
        if not items:
            return self.other.render(values)
        return "".join(self.body.render({**values, self.name: item}) for item in items)
