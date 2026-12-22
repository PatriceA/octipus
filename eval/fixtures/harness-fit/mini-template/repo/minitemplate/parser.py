import re

from .errors import TemplateError
from .lexer import tokens
from .nodes import Block, For, If, Print, Text

PATH = re.compile(r"\w+(\.\w+)*")


def parse(source):
    block, rest = _block(tokens(source), 0, None)
    return block


def _path(text, line):
    if not PATH.fullmatch(text):
        raise TemplateError(line, f"not a value: {text}")
    return text


def _block(items, at, opened):
    """The nodes from `at` to the end tag of `opened`, and the place after it."""
    nodes = []
    while at < len(items):
        token = items[at]
        at += 1
        if token.kind == "text":
            nodes.append(Text(token.text))
            continue
        if token.kind == "print":
            nodes.append(Print(_path(token.text, token.line)))
            continue
        words = token.text.split()
        if words == [f"end{opened.text.split()[0]}"] if opened else False:
            return Block(nodes), at
        if len(words) == 2 and words[0] == "if":
            body, at = _block(items, at, token)
            nodes.append(If(_path(words[1], token.line), body))
        elif len(words) == 4 and words[0] == "for" and words[2] == "in":
            body, at = _block(items, at, token)
            nodes.append(For(words[1], _path(words[3], token.line), body))
        else:
            raise TemplateError(token.line, f"unexpected tag: {token.text}")
    if opened:
        raise TemplateError(opened.line, f"{opened.text.split()[0]} is never closed")
    return Block(nodes), at
