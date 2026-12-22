from .decide import decide
from .groups import Groups
from .rules import Rule
from .tree import places


class App:
    def __init__(self, groups, rules, owners):
        self._groups = groups
        self._rules = rules
        self._owners = owners

    @classmethod
    def from_dict(cls, config):
        """`{"groups": {name: [member]}, "rules": [...], "owners": {path: user}}`.

        A group member is a user name, or `group:<name>` for a group.
        """
        return cls(
            Groups(config.get("groups", {})),
            [Rule(**rule) for rule in config.get("rules", [])],
            config.get("owners", {}),
        )

    def may(self, user, action, path):
        if self._owners.get(path) == user:
            return True
        who = [f"user:{user}"]
        who += [f"group:{name}" for name in self._groups.of(user)]
        who.append("everyone")
        matching = [rule for rule in self._rules if rule.matches(who, places(path), action)]
        return bool(matching) and decide(matching, places(path))
