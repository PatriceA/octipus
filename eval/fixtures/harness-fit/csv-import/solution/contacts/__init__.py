from .reader import read_rows

ALIASES = {"e-mail": "email", "mail": "email"}


def _column(name):
    name = name.strip().lower()
    return ALIASES.get(name, name)


def load(text, delimiter=","):
    rows = read_rows(text, delimiter)
    if not rows:
        return []
    header = [_column(name) for name in rows[0]]
    contacts = []
    by_email = {}
    for row in rows[1:]:
        values = dict(zip(header, row))
        name = values.get("name", "").strip()
        email = values.get("email", "").strip()
        tags = [t.strip() for t in values.get("tags", "").split(";") if t.strip()]
        if not name and not email:
            continue
        contact = by_email.get(email.lower()) if email else None
        if contact is None:
            contact = {"name": name, "email": email, "tags": []}
            contacts.append(contact)
            if email:
                by_email[email.lower()] = contact
        contact["name"] = contact["name"] or name
        for tag in tags:
            if tag not in contact["tags"]:
                contact["tags"].append(tag)
    return contacts
