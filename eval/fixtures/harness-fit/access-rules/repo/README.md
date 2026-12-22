# access

Answers one question: may this user do this to this document?

    app = App.from_dict(config)
    app.may("ada", "edit", "handbook/hr/leave.md")

The parts, each in its own file under `access/`:

| File | Job |
|---|---|
| `app.py` | reads the config, puts the parts together |
| `groups.py` | which groups a user is in, nested groups included |
| `tree.py` | the folders above a document |
| `rules.py` | the rules and which of them match |
| `decide.py` | from matching rules to yes or no |

How a decision is made is written down in [docs/policy.md](docs/policy.md). The
policy is right; where the code differs, the code is wrong.
