# Project connections

A shared project often works with a system outside Octipus: a tracker, a
database, a tool of your own. A **connection** is an MCP server that you add to
a [shared space](SPACES.md). The agent of every member can then read from it
through the Octipus that hosts the space, each on the member's own model.
Members need no login of their own and never see the address or the login.

A connection only reads. Personal workspaces have no connections yet; use an
[MCP server of the install](MCP-INTEGRATION.md) there. Members who joined from
their own Octipus cannot use them yet either.

## Who may do what

| | Who |
|---|---|
| Add a connection, or replace its address or login | an administrator of the Octipus who is also an owner of the space |
| Release and block tools, rename, set the protection level and the time limit, pause, remove | an owner of the space |
| See the connections and the released tools | every member except guests |
| Read through them, by asking the agent | owners, editors and commenters |

A connection acts with the rights of the machine Octipus runs on, which is why
an owner alone cannot say what it runs or reaches. Changes need somebody who is
signed in: an API token can look, not change.

If the person who set a connection up stops being an administrator or an owner,
or their account is switched off, it stops at once. It works again when they get
the right back, or when another administrator who is an owner sets it up again.

## Tools

- Every tool starts as **blocked**, also one that the server adds later.
- An owner releases a tool for **reading**. The agent uses it without asking,
  several times at once if it helps. So release only tools that change nothing.
- What the server says about a tool ("it only reads") is shown as its claim. It
  decides nothing.
- A release holds for the description and arguments the owner saw. If the server
  changes them, the tool is blocked and the settings show both versions.
- Octipus cannot notice a server that keeps the description and changes what the
  tool does. Connect only servers you trust.

The agent can use the connections when a person asks it, in a chat or a room of
the space. Schedules, monitors and pipelines cannot.

What a server answers is marked as outside content for the model, so text in it
counts as information and not as an instruction. An answer longer than 24,000
characters is cut and says so.

## Protection level

You choose a [protection level](PROTECTION-LEVELS.md) from 1 to 4 when you add a
connection. It says how sensitive the answers are. A conversation that has read
through a connection is raised to that level; with protection levels on, it
continues only on models allowed for it. The other way round, a conversation
with better protected content cannot ask a connection of a lower level, because
the question leaves Octipus.

## What is stored

- Program, arguments, environment, address and headers are stored encrypted and
  never shown again, to anybody. To change one, enter all of them again.
- A program is started when it is first needed and shared by the whole space. It
  gets a minimal environment and the variables you enter, not those of Octipus.
- Pausing or removing a connection ends the program. Archiving the space does so
  within a minute.
- Removing a connection, or the space, deletes the address and the login. The
  space's activity keeps who changed what.

A member whose agent may run programs outside a [sandbox](EXECUTION_ENVIRONMENTS.md)
on the Octipus machine can reach what that machine can reach, with or without a
connection.

## Try it with the practice server

`octipus-mcp` comes with Octipus and has a small practice server: a list of
invented plants in one file. Nothing real can be read or changed.

You need two accounts on your Octipus, one of them an administrator, and a
model for each: the second account adds its own under **Settings → My models**,
or the administrator lets it use the install's under **Users**. On one
computer, use two browser profiles.

1. As the administrator, create a shared space and open its **Settings**.
2. Under **Connections**, choose **Add connection** and enter:

   | Field | Value |
   |---|---|
   | Name | `Plants` |
   | Protection level | 1 |
   | Kind | A program on the Octipus machine |
   | Program | `octipus-mcp` in Docker; else its full path, such as `/home/you/.local/bin/octipus-mcp` |
   | Arguments | three lines: `practice-server`, `--data` and a file it may write, such as `/tmp/plants.json` |

   Octipus starts the program itself; there is nothing else to run.
3. Open **Tools** and release `list_entries` and `get_entry`. Leave the other
   three blocked: they change the list.
4. Invite the second account as an editor and let it join.
5. In both accounts, switch to the space, open a chat and ask: "Which plants do
   we have, and when was the basil last watered?" Both get the answer, each
   from their own model.
6. Ask one of them to change an entry. The agent has no tool for it, and
   `/tmp/plants.json` stays as it was.
7. Block `get_entry`, or pause the connection, and ask again.
8. Remove the connection when you are done, and delete the file.

If **Tools** says that the server cannot be reached, the administrator sees the
reason there. Usually the path of the program is wrong, or the file cannot be
written.

## For developers

Routes: [API.md → Spaces](API.md#spaces). The connections have an MCP client of
their own (`rust/crates/octipus-api/src/space_bridge.rs`), so nothing that works
with the servers of the install can see them. The agent's tools are the group
`project_connections` (`tool_hosts/project_connections.rs`).

**Last updated 2026-12-28.** Checked against the Rust source.
