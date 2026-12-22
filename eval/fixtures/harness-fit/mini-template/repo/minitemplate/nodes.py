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


@dataclass
class Text:
    text: str

    def render(self, values):
        return self.text


@dataclass
class Print:
    path: str

    def render(self, values):
        value = lookup(self.path, values)
        return "" if value is MISSING or value is None else html.escape(str(value))


@dataclass
class Block:
    nodes: list

    def render(self, values):
        return "".join(node.render(values) for node in self.nodes)


@dataclass
class If:
    path: str
    body: Block

    def render(self, values):
        value = lookup(self.path, values)
        return self.body.render(values) if value is not MISSING and value else ""


@dataclass
class For:
    name: str
    path: str
    body: Block

    def render(self, values):
        value = lookup(self.path, values)
        if value is MISSING:
            return ""
        return "".join(self.body.render({**values, self.name: item}) for item in value)
