# calc

To be written: `calc.py` with `evaluate(text, variables=None)`, which works out an
arithmetic expression and returns an `int` or a `float`.

**Values.** Numbers such as `12`, `0.5`, `.5` and `2e-3`, a whole number without `.`
or `e` being an `int`; names made of letters, digits and `_` that do not start with
a digit, looked up in `variables`.

**Operators**, from the weakest to the strongest:

1. `a ? b : c`, right to left; only the chosen side is worked out
2. `<`, `<=`, `>`, `>=`, `==`, `!=`, giving `1` or `0`; two in a row such as
   `1 < 2 < 3` are a mistake
3. `+` and `-`
4. `*`, `/` and `%`
5. a sign in front, `-a` or `+a`, any number of them
6. `^` (power), right to left: `2^3^2` is `2^9`. It binds stronger than a sign on
   its left, so `-2^2` is `-4`; its right side may have a sign, as in `2^-1`

`/` always gives a `float`; the others behave as in Python (`%` too). Spaces may
stand anywhere between the parts, and brackets group.

**Functions**: `min` and `max` with one or more arguments, `abs`, `sqrt` and `round`
with one. A function name without brackets is an ordinary variable.

**Mistakes** raise `CalcError(message, position)`, also defined in `calc.py`, with
the attribute `position`: the index in `text` of the first character of the part
that is wrong, and `len(text)` when the text ends too early. For a calculation that
cannot be done (division by zero, the root of a negative number) it is the operator
or the function name. An unknown variable or function, a wrong number of arguments
(the function name) and a character that means nothing are mistakes as well.

Do not use Python's own `eval`, `exec`, `compile` or `ast` for this.
