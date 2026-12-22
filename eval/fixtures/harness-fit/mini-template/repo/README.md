# minitemplate

    render("Hello {{ user.name }}!", {"user": {"name": "Ada"}})

- `{{ path }}` prints a value. A path walks through dicts, attributes and list
  indexes: `order.lines.0.text`. A missing value prints nothing.
- Printed values are HTML-escaped (`html.escape`, quotes included).
- `{% if path %} ... {% endif %}` keeps its body when the value is true in the
  sense of Python; a missing value is not.
- `{% for name in path %} ... {% endfor %}` repeats its body. The name is only
  known inside the loop and hides an outer value of the same name.
- Blocks nest. A mistake in a template raises `TemplateError` with the line it is
  on, as `line N: ...`.

## Planned: branches and filters

- `{% if a %} ... {% elif b %} ... {% else %} ... {% endif %}`, with any number
  of `elif`. `{% for x in xs %} ... {% else %} ... {% endfor %}` renders its
  `else` part when there is nothing to repeat, a missing value included. An
  `else` or `elif` where none is allowed (outside a block, after an `else`,
  `elif` in a `for`) is a mistake on its own line.
- Filters change a value: `{{ name|upper }}`, `{{ tags|join(", ")|upper }}`.
  They work wherever a path is allowed, in `if` and `for` too. Spaces around
  `|` and inside the brackets do not matter. An argument is a whole number or a
  string in double quotes, which may hold any character but `"` and line breaks.

  | Filter | Result |
  |---|---|
  | `upper`, `lower` | the text of the value |
  | `length` | `len`, 0 for a missing value |
  | `join("sep")` | the items' texts joined |
  | `round(n)` | the number with `n` digits, as Python's `round` |
  | `default("text")` | the argument when the value is missing, `None` or `""`, else the value |

  A missing value stays missing in the other filters. The final result is
  escaped, not the parts. An unknown filter, a missing or needless argument and
  anything unreadable are mistakes, reported even when that part of the template
  is never rendered.

The text is split into tokens by `lexer.py`, `parser.py` builds the tree, and
`nodes.py` renders it.
