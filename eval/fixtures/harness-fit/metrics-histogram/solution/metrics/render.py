def number(value):
    return str(int(value)) if value == int(value) else str(value)


def _escaped(text):
    return text.replace("\\", "\\\\").replace("\n", "\\n")


def header(name, help, kind):
    return [f"# HELP {name} {_escaped(help)}", f"# TYPE {name} {kind}"]


def sample(name, labels, value):
    inner = ",".join('{}="{}"'.format(key, _escaped(text).replace('"', '\\"')) for key, text in labels)
    return f"{name}{{{inner}}} {number(value)}" if inner else f"{name} {number(value)}"
