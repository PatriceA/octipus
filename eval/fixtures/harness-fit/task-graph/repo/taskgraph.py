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
        self._needs[name] = set(needs)
        self._run[name] = run

    def order(self, targets):
        out = []
        seen = []

        def visit(name, path):
            if name in path:
                raise CycleError(path + [name])
            if name in seen:
                return
            if name not in self._needs:
                raise UnknownTask(name)
            out.append(name)
            for need in self._needs[name]:
                visit(need, path + [name])
            seen.append(name)

        for target in targets:
            visit(target, [])
        return list(reversed(out))

    def execute(self, targets):
        result = {}
        for name in self.order(targets):
            if any(result[n] == "failed" for n in self._needs[name]):
                result[name] = "skipped"
                continue
            try:
                self._run[name]()
                result[name] = "ok"
            except Exception:
                result[name] = "failed"
        return result
