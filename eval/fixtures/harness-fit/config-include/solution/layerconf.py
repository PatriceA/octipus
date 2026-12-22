import os
import re

REFERENCE = re.compile(r"\$\$\{|\$\{([^}]*)\}")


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


def _read(settings, path, open_files):
    section = ""
    with open(path, encoding="utf-8") as file:
        lines = file.read().splitlines()
    for number, line in enumerate(lines, 1):
        line = line.strip()
        if not line or line.startswith("#"):
            continue
        include = re.fullmatch(r"include(\??)\s+([^=]+)", line)
        if re.fullmatch(r"\[[\w.]+\]", line):
            section = line[1:-1] + "."
        elif include:
            other = os.path.normpath(os.path.join(os.path.dirname(path), include.group(2)))
            if not os.path.exists(other):
                if include.group(1):
                    continue
                raise ConfigError(f"{path}:{number}: no such file: {other}")
            real = os.path.realpath(other)
            if real in open_files:
                raise ConfigError(f"{path}:{number}: {other} includes itself")
            _read(settings, other, open_files + [real])
        elif "=" in line:
            key, _, value = line.partition("=")
            settings._values[section + key.strip()] = (value.strip(), path, number)
        else:
            raise ConfigError(f"{path}:{number}: cannot read: {line}")


def load(path):
    settings = Settings()
    _read(settings, path, [os.path.realpath(path)])
    raw = dict(settings._values)

    def resolve(key, users):
        text, file, line = raw[key]

        def replace(match):
            name = match.group(1)
            if name is None:
                return "${"
            if name not in raw:
                raise ConfigError(f"{file}:{line}: unknown setting: {name}")
            if name in users:
                raise ConfigError(f"{file}:{line}: {name} refers to itself")
            return resolve(name, users + [name])

        return REFERENCE.sub(replace, text)

    for key, (_, file, line) in raw.items():
        settings._values[key] = (resolve(key, [key]), file, line)
    return settings
