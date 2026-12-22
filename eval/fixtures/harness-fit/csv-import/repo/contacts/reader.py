def read_rows(text, delimiter=","):
    """The rows of a delimited table, each a list of strings."""
    rows = []
    for line in text.split("\n"):
        if not line:
            continue
        rows.append(_fields(line, delimiter))
    return rows


def _fields(line, delimiter):
    fields = []
    value = ""
    quoted = False
    for char in line:
        if char == '"':
            quoted = not quoted
        elif char == delimiter and not quoted:
            fields.append(value)
            value = ""
        else:
            value += char
    fields.append(value)
    return fields
