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
channels = true  # no Telegram, Slack, Teams, WhatsApp or email chat
browser = true   # no browser tools for agents
```

Both sections are optional. Write each setting's whole key in quotes; the keys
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

## What holds, and what does not

- A locked setting is refused on the Settings page, the API, the module switches
  and every other way Octipus itself changes settings. When you remove it from
  the file, the value stays until someone changes it.
- Secrets cannot be locked. To keep the chat bots off, use `channels = true`;
  a locked token setting would not do it, as tokens also come from the vault.
- `browser = true` removes the agents' browser tools, the browser extension
  included. Web search keeps working. A vendor CLI or an MCP server with a
  browser of its own is not affected.
- To run signed plugins only, lock `plugins.requireSignature`, and lock
  `plugins.trustedPublishers` too, or an administrator can add a key.
- There is no cap on tool permissions or on the permission mode of vendor CLIs
  yet.
- The file is only as safe as the server. Whoever can edit it, change the
  service's environment or write to the database can get around it. Make it
  writable by root only, and do not run agents' shell commands as root.
