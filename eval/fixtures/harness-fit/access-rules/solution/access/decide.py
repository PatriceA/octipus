def _rank(who):
    return ["user", "group", "everyone"].index(who.split(":")[0])


def decide(rules, places):
    """Whether the matching `rules` allow the action."""
    best = min(rules, key=lambda rule: (places.index(rule.where), _rank(rule.who), rule.effect != "deny"))
    return best.effect == "allow"
