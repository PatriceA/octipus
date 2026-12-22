def read_rows(text, delimiter=","):
    """The rows of a delimited table, each a list of strings."""
    rows = []
    fields = []
    value = ""
    was_quoted = False
    line = 1
    i = 0

    def end_row():
        nonlocal fields, value, was_quoted
        if fields or value or was_quoted:
            rows.append(fields + [value])
        fields, value, was_quoted = [], "", False

    while i < len(text):
        char = text[i]
        if char == '"' and not value and not was_quoted:
            start = line
            was_quoted = True
            i += 1
            while True:
                if i >= len(text):
                    raise ValueError(f"unfinished quoted field, started on line {start}")
                if text[i] == '"':
                    if text[i + 1:i + 2] != '"':
                        break
                    i += 1
                elif text[i] == "\n":
                    line += 1
                value += text[i]
                i += 1
        elif char == delimiter:
            fields.append(value)
            value, was_quoted = "", False
        elif char == "\n" or text.startswith("\r\n", i):
            end_row()
            line += 1
            i += char == "\r"
        else:
            value += char
        i += 1
    end_row()
    return rows
