# Managed policy file

A file an operator puts on the server to set limits that nobody can lift from
inside Octipus, an administrator of Octipus included.

## The file

```toml
# Locked: written into the settings at every start, and no change is accepted.
[settings]
"plugins.requireSignature" = true
"plugins.trustedPublishers" = []

[disable]
channels = true  # no Telegram, Slack, Discord, Mattermost, Teams, WhatsApp or email chat
browser = true   # no browser tools for agents
guest_links = true  # no guest links to chats (docs/GUEST-LINKS.md)

[vendor_cli]
max_mode = "workspace"  # or "safe"; see below
```

Every section is optional. Write each setting's whole key in quotes; the keys
are those of the Settings page. Octipus reads `/etc/octipus/policy.toml` when
it exists, else the file `OCTIPUS_POLICY_FILE` names. It is read at start, so
restart after a change.

Check a file before you rely on it:

```bash
octi policy check /etc/octipus/policy.toml
```

It prints what the file limits, or every problem with it, and needs no
database. **A file that does not check out stops the server from starting**: an
unknown key or section, a value the setting does not take, or a setting that
cannot be locked.

## The cap on vendor CLIs

Models that run through a vendor CLI have a permission mode on their row:
`safe`, `workspace` or `full`. `max_mode` holds every run to at most that mode,
whatever the row or the chat session asks for. The model page still shows the
row's own value.

| CLI (GLM and Kimi run as Claude Code) | under `workspace` | under `safe` |
|---|---|---|
| Claude Code | edits files in its folder; anything else asks in Octipus | everything asks in Octipus |
| Codex | writes in its folder | reads only |
| Mistral Vibe | `accept-edits` | `plan` |

A capped Claude Code run reads no settings file of the server account or of the
project, and takes no allowed-tools list from the row. Antigravity, Copilot, Grok
Build and Muse Code use only Octipus's tools in an Octipus run, so Octipus's tool
permissions decide every call and there is nothing to cap.

**Codex and Mistral Vibe still read their own config files**, which can allow
more than the mode does. If that matters, make those files writable by an
administrator only, or do not add those CLIs as models.

## What holds, and what does not

- A locked setting is refused on the Settings page, the API, the module switches
  and every other way Octipus itself changes settings. When you remove it from
  the file, the value stays until someone changes it.
- Secrets cannot be locked. To keep the chat bots off, use `channels = true`;
  a locked token setting would not do it, as tokens also come from the vault.
- `browser = true` removes the agents' browser tools, the browser extension
  included. Web search keeps working. A vendor CLI or an MCP server with a
  browser of its own is not affected.
- `guest_links = true` stops guest links from being made and ends what the
  existing ones show.
- To run signed plugins only, lock `plugins.requireSignature`, and lock
  `plugins.trustedPublishers` too, or an administrator can add a key.
- The cap is for vendor CLIs. Octipus's own tool permissions, and a pipeline
  run that approves its gates itself, are not capped.
- The file is only as safe as the server. Whoever can edit it, change the
  service's environment or write to the database can get around it. Make it
  writable by root only, and do not run agents' shell commands as root.
