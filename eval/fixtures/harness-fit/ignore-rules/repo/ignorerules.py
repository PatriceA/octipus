import re


def _translate(pattern):
    """The regular expression of a pattern without `!` and trailing `/`."""
    out = ""
    i = 0
    while i < len(pattern):
        char = pattern[i]
        if pattern.startswith("**", i):
            out += ".*"
            i += 2
            continue
        if char == "*":
            out += "[^/]*"
        elif char == "?":
            out += "."
        elif char == "[":
            end = pattern.find("]", i + 1)
            if end < 0:
                out += re.escape(char)
            else:
                out += pattern[i:end + 1]
                i = end
        else:
            out += char
        i += 1
    return out


class Rules:
    def __init__(self, text):
        self._rules = []
        for line in text.splitlines():
            line = line.strip()
            if not line or line.startswith("#"):
                continue
            negated = line.startswith("!")
            if negated:
                line = line[1:]
            only_dirs = line.endswith("/")
            line = line.rstrip("/")
            anchored = "/" in line
            regex = _translate(line.lstrip("/"))
            if not anchored:
                regex = "(?:.*/)?" + regex
            self._rules.append((re.compile(regex), negated, only_dirs))

    def ignored(self, path, is_dir=False):
        for regex, negated, only_dirs in self._rules:
            if only_dirs and not is_dir:
                continue
            if regex.match(path):
                return not negated
        return False
