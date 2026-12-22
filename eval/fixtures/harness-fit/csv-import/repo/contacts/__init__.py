from .reader import read_rows

ALIASES = {"e-mail": "email", "mail": "email"}


def _column(name):
    name = name.lower()
    return ALIASES.get(name, name)


def load(text, delimiter=","):
    rows = read_rows(text, delimiter)
    if not rows:
        return []
    header = [_column(name) for name in rows[0]]
    contacts = {}
    for row in rows[1:]:
        values = dict(zip(header, row))
        name = values["name"].strip()
        email = values["email"].strip()
        tags = [t.strip() for t in values["tags"].split(";")]
        if email in contacts:
            contacts[email]["tags"].extend(tags)
        else:
            contacts[email] = {"name": name, "email": email, "tags": tags}
    return list(contacts.values())
