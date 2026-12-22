def _wrap(text, width):
    lines = []
    for paragraph in text.split("\n"):
        line = ""
        for word in paragraph.split(" ") if width else [paragraph]:
            if width and line and len(line) + 1 + len(word) > width:
                lines.append(line)
                line = ""
            line = f"{line} {word}" if line else word
            while width and len(line) > width:
                lines.append(line[:width])
                line = line[width:]
        lines.append(line)
    return lines


def _is_number(value):
    return isinstance(value, (int, float)) and not isinstance(value, bool)


def format_table(rows, columns, max_width=None):
    cells = [[_wrap(title, max_width) for _, title in columns]]
    for row in rows:
        values = [row.get(key) for key, _ in columns]
        cells.append([_wrap("" if v is None else str(v), max_width) for v in values])
    widths = [max(len(line) for row in cells for line in row[i]) for i in range(len(columns))]
    right = []
    for key, _ in columns:
        filled = [row[key] for row in rows if row.get(key) is not None]
        right.append(bool(filled) and all(_is_number(v) for v in filled))
    out = []
    for number, row in enumerate(cells):
        for n in range(max(len(cell) for cell in row)):
            parts = []
            for i, cell in enumerate(row):
                text = cell[n] if n < len(cell) else ""
                parts.append(text.rjust(widths[i]) if right[i] else text.ljust(widths[i]))
            out.append("  ".join(parts).rstrip())
        if number == 0:
            out.append("  ".join("-" * width for width in widths))
    return "\n".join(out)
