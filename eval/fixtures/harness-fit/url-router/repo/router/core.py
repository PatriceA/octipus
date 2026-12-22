from dataclasses import dataclass, field

from .pattern import Pattern


class NotFound(Exception):
    pass


@dataclass
class Match:
    handler: object
    params: dict = field(default_factory=dict)


class Router:
    def __init__(self):
        self._routes = []

    def add(self, method, path, handler, name=None):
        self._routes.append((method, Pattern(path), handler))

    def match(self, method, path):
        for wanted, pattern, handler in self._routes:
            params = pattern.match(path)
            if params is not None and wanted == method:
                return Match(handler, params)
        raise NotFound(path)
