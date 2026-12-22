def _rank(who):
    return ["user", "group", "everyone"].index(who.split(":")[0])


def decide(rules, places):
    """Whether the matching `rules` allow the action."""
    best = min(rules, key=lambda rule: (_rank(rule.who), places.index(rule.where)))
    return best.effect == "allow"
