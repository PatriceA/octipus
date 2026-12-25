# Agent packages

One JSON file that shares a way of working. **Skills → Packages** builds one and
installs one.

## What a package holds

| Part | What | Installed as |
|---|---|---|
| Persona | The assistant's name, tone and narration | Replaces yours, only when you tick it |
| Roles | Instructions, tools, delegation and limits, as on the Roles page | For everyone on this Octipus; an administrator only |
| Skills | As in a [skill bundle](SKILL-EXCHANGE.md), with the package roles that use them | Your own skills |
| Connectors | Name, address and why the package needs it | Not installed; add them under MCP servers |
| Schedules | A repeating task for an agent: name, cron, time zone, prompt | Switched off |
| Sample tasks | Up to five tasks to try it with | Links that open a new chat with the task written out; nothing is sent |

It holds no memory, no conversations, no keys and no connections. Of a persona,
facts about you stay behind. Of a schedule, only the task and its time leave:
no watch, command, webhook or notification address can be in a package.

## Before you share or install

Building and reviewing a package point out where it holds:

- what looks like a key or password,
- an e-mail address, phone number or card number,
- characters you cannot see,
- a command that deletes data, asks for root or runs a download.

The check reads text; it cannot tell what instructions will make a model do.
It warns and leaves the choice to you, so read the instructions before you
install a package from someone else. Packages are not signed yet.

## Installing

Only what you tick is written, in one step. A role, skill or schedule name you
already have is kept and the package's one is left out. Switch a schedule on in
**Hooks & schedules**, and set the time you want there.

## The file

```json
{
  "format": "octipus-agent-package",
  "version": 1,
  "name": "Bookkeeping",
  "description": "Keeps the books",
  "persona": { "name": "Ledger", "tone": "dry", "narration": "off" },
  "roles": [{ "role": "bookkeeper", "toolIds": ["filesystem"], "systemPromptTemplate": "Keep the books." }],
  "skills": [{ "name": "VAT rules", "category": "general", "description": "How VAT works", "content": "Charge VAT.",
    "principles": [], "bestPractices": [], "antiPatterns": [], "frameworks": [], "roles": ["bookkeeper"] }],
  "connectors": [{ "name": "Books", "url": "https://books.example/mcp", "why": "Reads invoices" }],
  "schedules": [{ "name": "Month end", "cron": "0 9 1 * *", "timezone": "UTC", "prompt": "Close the month." }],
  "tryIt": ["Check last month."]
}
```

Unknown fields are refused. A package is at most 1 MiB, with 10 roles, 50
skills, 20 connectors and 20 schedules.

## API

`POST /api/agent-packages/export`, `/preview` and `/install`. `preview` writes
nothing and returns a `contentHash`; `install` needs it together with the same
text and the names of the parts to install.
