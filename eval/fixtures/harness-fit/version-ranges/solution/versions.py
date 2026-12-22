import re

NUMBER = r"(0|[1-9][0-9]*)"
PART = r"(?:0|[1-9][0-9]*|[0-9]*[A-Za-z-][0-9A-Za-z-]*)"
VERSION = re.compile(rf"{NUMBER}\.{NUMBER}\.{NUMBER}(?:-({PART}(?:\.{PART})*))?(?:\+[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*)?")
PARTIAL = re.compile(rf"{NUMBER}(?:\.{NUMBER})?(?:\.[x*])?")


def _version(text):
    """`((major, minor, patch), pre-release parts)`."""
    match = VERSION.fullmatch(text)
    if not match:
        raise ValueError(f"not a version: {text!r}")
    return tuple(int(n) for n in match.groups()[:3]), match[4].split(".") if match[4] else []


def _key(version):
    numbers, pre = version
    parts = [(0, int(p), "") if p.isdigit() else (1, 0, p) for p in pre]
    return numbers, not pre, parts


def compare(a, b):
    a, b = _key(_version(a)), _key(_version(b))
    return (a > b) - (a < b)


def _up_to(numbers, place):
    """The lowest numbers that differ from `numbers` at `place`."""
    return numbers[:place] + (numbers[place] + 1,) + (0,) * (2 - place)


def _condition(text):
    """`(test, named version or None)`; the test takes a parsed version."""
    if text == "*":
        return lambda version: True, None
    operator, rest = re.fullmatch(r"(<=|>=|[<>=^~]?)(.*)", text).groups()
    partial = PARTIAL.fullmatch(rest)
    if operator in ("", "^", "~") and partial:
        if operator and re.search("[x*]", rest):
            raise ValueError(f"not a range: {text!r}")
        given = [int(n) for n in partial.groups() if n is not None]
        named, low = None, (tuple(given + [0, 0])[:3], [])
    elif operator in ("", "="):
        named = _version(rest)
        return lambda version: _key(version) == _key(named), named
    else:
        given = [0, 0, 0]
        named = low = _version(rest)
    if operator in ("<", ">", "<=", ">="):
        limit = _key(named)
        return {
            "<": lambda v: _key(v) < limit,
            ">": lambda v: _key(v) > limit,
            "<=": lambda v: _key(v) <= limit,
            ">=": lambda v: _key(v) >= limit,
        }[operator], named
    place = len(given) - 1
    if operator == "^":
        place = next((i for i, n in enumerate(low[0][:place + 1]) if n), place)
    elif operator == "~":
        place = min(place, 1)
    high = _up_to(low[0], place)
    return lambda version: _key(version) >= _key(low) and version[0] < high, named


def _alternatives(text):
    out = []
    for alternative in text.split("||"):
        conditions = [_condition(word) for word in alternative.split()]
        if not conditions:
            raise ValueError(f"not a range: {text!r}")
        out.append(conditions)
    return out


def _matches(version, alternatives):
    for conditions in alternatives:
        if version[1] and not any(named and named[1] and named[0] == version[0] for _, named in conditions):
            continue
        if all(test(version) for test, _ in conditions):
            return True
    return False


def matches(version, range):
    return _matches(_version(version), _alternatives(range))


def best(versions, range):
    alternatives = _alternatives(range)
    fits = [text for text in versions if _matches(_version(text), alternatives)]
    return max(fits, key=lambda text: _key(_version(text)), default=None)
