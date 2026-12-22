def header(name, help, kind):
    return [f"# HELP {name} {help}", f"# TYPE {name} {kind}"]


def sample(name, labels, value):
    inner = ",".join(f'{key}="{text}"' for key, text in labels)
    return f"{name}{{{inner}}} {value}" if inner else f"{name} {value}"
