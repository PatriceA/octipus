import re


def _translate(pattern):
    """The regular expression of a pattern without `!` and trailing `/`."""
    out = ""
    i = 0
    while i < len(pattern):
        char = pattern[i]
        if pattern.startswith("**/", i) and (i == 0 or pattern[i - 1] == "/"):
            out += "(?:.*/)?"
            i += 3
            continue
        if pattern[i:] == "**" and pattern[:i].endswith("/"):
            out += ".+"
            break
        if char == "*":
            out += "[^/]*"
        elif char == "?":
            out += "[^/]"
        elif char == "[" and pattern.find("]", i + 2) > 0:
            end = pattern.find("]", i + 2)
            body = pattern[i + 1:end].replace("\\", "\\\\")
            out += "(?!/)[" + ("^" + body[1:] if body.startswith("!") else body) + "]"
            i = end
        else:
            out += re.escape(char)
        i += 1
    return out


class Rules:
    def __init__(self, text):
        self._rules = []
        for line in text.splitlines():
            line = line.rstrip(" ")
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

    def _matched(self, path, is_dir):
        for regex, negated, only_dirs in reversed(self._rules):
            if only_dirs and not is_dir:
                continue
            if regex.fullmatch(path):
                return not negated
        return False

    def ignored(self, path, is_dir=False):
        parts = path.split("/")
        for depth in range(1, len(parts)):
            if self._matched("/".join(parts[:depth]), True):
                return True
        return self._matched(path, is_dir)
