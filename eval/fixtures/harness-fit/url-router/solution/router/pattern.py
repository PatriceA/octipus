import re
from urllib.parse import quote, unquote

KINDS = ["text", "int", "str", "path"]


class Pattern:
    """A path such as `/users/<int:id>/posts`."""

    def __init__(self, path):
        self.path = path
        # (kind, the fixed text or the parameter's name)
        self.parts = []
        for part in path.split("/")[1:]:
            if part.startswith("<") and part.endswith(">"):
                kind, _, name = part[1:-1].rpartition(":")
                self.parts.append((kind or "str", name))
            else:
                self.parts.append(("text", part))
        names = [text for kind, text in self.parts if kind != "text"]
        if any(kind not in KINDS for kind, _ in self.parts):
            raise ValueError(f"unknown kind of parameter: {path}")
        if any(kind == "path" for kind, _ in self.parts[:-1]) or len(set(names)) < len(names):
            raise ValueError(f"not a route: {path}")

    @property
    def rank(self):
        """Smaller is more exact."""
        return [KINDS.index(kind) for kind, _ in self.parts]

    def match(self, path):
        """The parameters as a dict, or None when `path` does not fit."""
        given = [unquote(part) for part in path.split("/")[1:]]
        if self.parts and self.parts[-1][0] == "path" and len(given) >= len(self.parts):
            last = len(self.parts) - 1
            if not all(given[last:]):
                return None
            given = given[:last] + ["/".join(given[last:])]
        if len(given) != len(self.parts):
            return None
        params = {}
        for (kind, text), value in zip(self.parts, given):
            if kind == "text":
                if text != value:
                    return None
            elif not value or kind == "int" and not re.fullmatch("[0-9]+", value):
                return None
            else:
                params[text] = int(value) if kind == "int" else value
        return params

    def fill(self, params):
        names = {text for kind, text in self.parts if kind != "text"}
        if names != set(params):
            raise ValueError(f"{self.path} takes {sorted(names)}")
        out = []
        for kind, text in self.parts:
            value = text if kind == "text" else str(params[text])
            if kind != "text" and not value or kind == "int" and not re.fullmatch("[0-9]+", value):
                raise ValueError(f"{value!r} does not fit {text}")
            out.append(quote(value, safe="/" if kind == "path" else ""))
        return "/" + "/".join(out)
