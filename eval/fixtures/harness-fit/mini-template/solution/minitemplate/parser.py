import re

from .errors import TemplateError
from .lexer import tokens
from .nodes import FILTERS, Block, For, If, Print, Text, Value

PATH = re.compile(r"\w+(\.\w+)*")
FILTER = re.compile(r'\s*\|\s*(\w+)\s*(?:\(\s*(-?\d+|"[^"\n]*")\s*\))?')


def parse(source):
    block, _, _ = _block(tokens(source), 0, None, ())
    return block


def _value(text, line):
    text = text.strip()
    path = PATH.match(text)
    if not path:
        raise TemplateError(line, f"not a value: {text}")
    filters = []
    at = path.end()
    while at < len(text):
        match = FILTER.match(text, at)
        if not match:
            raise TemplateError(line, f"not a value: {text}")
        name, argument = match.groups()
        if name not in FILTERS:
            raise TemplateError(line, f"unknown filter: {name}")
        kind = FILTERS[name][0]
        if argument is not None:
            argument = argument[1:-1] if argument.startswith('"') else int(argument)
        if (kind is None) != (argument is None) or kind and not isinstance(argument, kind):
            raise TemplateError(line, f"wrong argument for {name}")
        filters.append((name, argument))
        at = match.end()
    return Value(path.group(), filters)


def _block(items, at, opened, ends):
    """The nodes from `at` to one of the tags `ends`, that tag and the place after it."""
    nodes = []
    while at < len(items):
        token = items[at]
        at += 1
        if token.kind == "text":
            nodes.append(Text(token.text))
            continue
        if token.kind == "print":
            nodes.append(Print(_value(token.text, token.line)))
            continue
        word, _, rest = token.text.partition(" ")
        if word in ends and (word == "elif" or not rest):
            return Block(nodes), token, at
        loop = re.fullmatch(r"(\w+)\s+in\s+(.+)", rest.strip(), re.S)
        if word == "if" and rest:
            node, at = _if(items, at, token, rest)
            nodes.append(node)
        elif word == "for" and loop:
            value = _value(loop.group(2), token.line)
            body, end, at = _block(items, at, token, ("else", "endfor"))
            other = Block([])
            if end.text == "else":
                other, _, at = _block(items, at, token, ("endfor",))
            nodes.append(For(loop.group(1), value, body, other))
        else:
            raise TemplateError(token.line, f"unexpected tag: {token.text}")
    if opened:
        raise TemplateError(opened.line, f"{opened.text.split()[0]} is never closed")
    return Block(nodes), None, at


def _if(items, at, token, condition):
    value = _value(condition, token.line)
    body, end, at = _block(items, at, token, ("elif", "else", "endif"))
    other = Block([])
    if end.text == "else":
        other, _, at = _block(items, at, token, ("endif",))
    elif end.text != "endif":
        other, at = _if(items, at, end, end.text.partition(" ")[2])
    return If(value, body, other), at
