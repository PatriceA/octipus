from dataclasses import dataclass, field

from .pattern import Pattern


class NotFound(Exception):
    pass


class MethodNotAllowed(Exception):
    def __init__(self, allowed):
        super().__init__(f"allowed: {', '.join(allowed)}")
        self.allowed = allowed


@dataclass
class Match:
    handler: object
    params: dict = field(default_factory=dict)


class Router:
    def __init__(self):
        self._routes = []
        self._names = {}

    def add(self, method, path, handler, name=None):
        pattern = Pattern(path)
        if name in self._names:
            raise ValueError(f"the name {name} is taken")
        if name is not None:
            self._names[name] = pattern
        self._routes.append((method, pattern, handler))

    def match(self, method, path):
        fits = []
        for wanted, pattern, handler in self._routes:
            params = pattern.match(path)
            if params is not None:
                fits.append((pattern.rank, wanted, Match(handler, params)))
        if not fits:
            raise NotFound(path)
        mine = [fit for fit in fits if fit[1] == method]
        if not mine:
            raise MethodNotAllowed(sorted({fit[1] for fit in fits}))
        return min(mine, key=lambda fit: fit[0])[2]

    def url_for(self, name, **params):
        return self._names[name].fill(params)
