class UnknownTask(Exception):
    pass


class CycleError(Exception):
    def __init__(self, path):
        super().__init__(" -> ".join(path))
        self.path = path


class Graph:
    def __init__(self):
        self._needs = {}
        self._run = {}

    def add(self, name, needs=(), run=None):
        if name in self._needs:
            raise ValueError(f"task {name} exists already")
        self._needs[name] = list(needs)
        self._run[name] = run

    def order(self, targets):
        out = []

        def visit(name, path):
            if name in path:
                raise CycleError(path[path.index(name):] + [name])
            if name in out:
                return
            if name not in self._needs:
                raise UnknownTask(f"{name}, needed by {path[-1] if path else 'target'}")
            for need in self._needs[name]:
                visit(need, path + [name])
            out.append(name)

        for target in targets:
            visit(target, [])
        return out

    def execute(self, targets):
        result = {}
        for name in self.order(targets):
            if any(result[n] != "ok" for n in self._needs[name]):
                result[name] = "skipped"
                continue
            try:
                if self._run[name] is not None:
                    self._run[name]()
                result[name] = "ok"
            except Exception:
                result[name] = "failed"
        return result
