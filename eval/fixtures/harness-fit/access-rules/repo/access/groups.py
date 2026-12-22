class Groups:
    def __init__(self, members):
        self._members = members

    def of(self, user):
        """The names of all groups `user` is in."""
        found = [name for name, members in self._members.items() if user in members]
        for inner in list(found):
            for name, members in self._members.items():
                if f"group:{inner}" in members and name not in found:
                    found.append(name)
        return found
