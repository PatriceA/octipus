import math
import operator
import re

TOKEN = re.compile(r"\s*(?:(?P<number>(?:\d+\.?\d*|\.\d+)(?:[eE][+-]?\d+)?)|(?P<name>[^\W\d]\w*)|(?P<sign><=|>=|==|!=|[-+*/%^()<>?:,]))")
COMPARE = {"<": operator.lt, "<=": operator.le, ">": operator.gt, ">=": operator.ge, "==": operator.eq, "!=": operator.ne}
CALCULATE = {"+": operator.add, "-": operator.sub, "*": operator.mul, "/": operator.truediv, "%": operator.mod, "^": operator.pow}
FUNCTIONS = {"min": min, "max": max, "abs": abs, "sqrt": math.sqrt, "round": round}


class CalcError(Exception):
    def __init__(self, message, position):
        super().__init__(f"{message} (at {position})")
        self.position = position


def _tokens(text):
    out = []
    at = 0
    while text[at:].strip():
        match = TOKEN.match(text, at)
        if not match:
            start = len(text) - len(text[at:].lstrip())
            raise CalcError("unexpected character", start)
        kind = match.lastgroup
        out.append((kind, match[kind], match.start(kind)))
        at = match.end()
    return out + [("end", "", len(text))]


class _Reader:
    """Reads the tokens into functions, which are called only when needed."""

    def __init__(self, text, variables):
        self.tokens = _tokens(text)
        self.variables = variables

    def take(self, *signs):
        if self.tokens[0][0] == "sign" and self.tokens[0][1] in signs:
            return self.tokens.pop(0)
        return None

    def expect(self, sign):
        if not self.take(sign):
            raise CalcError(f"expected {sign!r}", self.tokens[0][2])

    def choice(self):
        condition = self.comparison()
        if not self.take("?"):
            return condition
        yes = self.choice()
        self.expect(":")
        no = self.choice()
        return lambda: yes() if condition() else no()

    def comparison(self):
        left = self.sum()
        sign = self.take(*COMPARE)
        if not sign:
            return left
        right = self.sum()
        return lambda: int(COMPARE[sign[1]](left(), right()))

    def chain(self, part, *signs):
        left = part()
        while sign := self.take(*signs):
            left = _calculation(sign, left, part())
        return left

    def sum(self):
        return self.chain(self.product, "+", "-")

    def product(self):
        return self.chain(self.signed, "*", "/", "%")

    def signed(self):
        sign = self.take("-", "+")
        if not sign:
            return self.power()
        value = self.signed()
        return (lambda: -value()) if sign[1] == "-" else value

    def power(self):
        left = self.value()
        sign = self.take("^")
        return _calculation(sign, left, self.signed()) if sign else left

    def value(self):
        if self.take("("):
            inner = self.choice()
            self.expect(")")
            return inner
        kind, text, position = self.tokens[0]
        if kind == "number":
            self.tokens.pop(0)
            number = int(text) if text.isdigit() else float(text)
            return lambda: number
        if kind != "name":
            raise CalcError("expected a value", position)
        self.tokens.pop(0)
        if self.take("("):
            return self.call(text, position)
        if text not in self.variables:
            raise CalcError(f"unknown variable {text}", position)
        return lambda: self.variables[text]

    def call(self, name, position):
        arguments = []
        if not self.take(")"):
            arguments.append(self.choice())
            while self.take(","):
                arguments.append(self.choice())
            self.expect(")")
        if name not in FUNCTIONS:
            raise CalcError(f"unknown function {name}", position)
        if not arguments or len(arguments) > 1 and name not in ("min", "max"):
            raise CalcError(f"wrong number of arguments for {name}", position)

        def call():
            values = [argument() for argument in arguments]
            try:
                return FUNCTIONS[name](values if name in ("min", "max") else values[0])
            except ValueError as error:
                raise CalcError(str(error), position) from None
        return call


def _calculation(sign, left, right):
    def calculate():
        a, b = left(), right()
        try:
            return CALCULATE[sign[1]](a, b)
        except ZeroDivisionError as error:
            raise CalcError(str(error), sign[2]) from None
    return calculate


def evaluate(text, variables=None):
    reader = _Reader(text, variables or {})
    result = reader.choice()
    if reader.tokens[0][0] != "end":
        raise CalcError("unexpected input", reader.tokens[0][2])
    return result()
