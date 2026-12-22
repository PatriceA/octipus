import re


class ConfigError(Exception):
    pass


class Settings:
    def __init__(self):
        self._values = {}

    def __getitem__(self, key):
        return self._values[key][0]

    def __contains__(self, key):
        return key in self._values

    def keys(self):
        return sorted(self._values)

    def origin(self, key):
        _, file, line = self._values[key]
        return f"{file}:{line}"


def load(path):
    settings = Settings()
    section = ""
    with open(path, encoding="utf-8") as file:
        lines = file.read().splitlines()
    for number, line in enumerate(lines, 1):
        line = line.strip()
        if not line or line.startswith("#"):
            continue
        if re.fullmatch(r"\[[\w.]+\]", line):
            section = line[1:-1] + "."
        elif "=" in line:
            key, _, value = line.partition("=")
            settings._values[section + key.strip()] = (value.strip(), path, number)
        else:
            raise ConfigError(f"{path}:{number}: cannot read: {line}")
    return settings
