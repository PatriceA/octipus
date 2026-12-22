import re
from dataclasses import dataclass

TOKEN = re.compile(r"\{\{(.*?)\}\}|\{%(.*?)%\}", re.S)


@dataclass
class Token:
    kind: str  # "text", "print" or "tag"
    text: str
    line: int


def tokens(source):
    out = []
    at = 0
    for match in TOKEN.finditer(source):
        if match.start() > at:
            out.append(Token("text", source[at:match.start()], source.count("\n", 0, at) + 1))
        line = source.count("\n", 0, match.start()) + 1
        if match.group(1) is not None:
            out.append(Token("print", match.group(1).strip(), line))
        else:
            out.append(Token("tag", match.group(2).strip(), line))
        at = match.end()
    if at < len(source):
        out.append(Token("text", source[at:], source.count("\n", 0, at) + 1))
    return out
