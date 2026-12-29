# Project connections

A shared project often works with a system outside Octipus: a tracker, a
database, a tool of your own. A **connection** is an MCP server that you add to
a [shared space](SPACES.md). The agent of every member can then read from it
through the Octipus that hosts the space, each on the member's own model.
Members need no login of their own and are not shown the address or the login.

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
- A release holds for what the owner saw: name, title, description, arguments,
  what the answer looks like and the server's claims. If the server changes any
  of it, the tool is blocked and the settings show both versions.
- Releases stay when an administrator replaces the address or login. They count
  for the new server as far as it describes its tools in exactly the same way.
  Block the tools first if you do not want that.
- Octipus cannot notice a server that keeps the description and changes what the
  tool does. Connect only servers you trust.

The agent can use the connections when a person asks it, in a chat or a room of
the space. Schedules, monitors, hooks and pipelines cannot, nor the agents they
start. Two cases count as asked by a person:

- a chat message sent with a person's own API token;
- in a room that answers without being asked, its answer to an open question. It
  reads on behalf of the member who posted the question.

What a server answers is marked as outside content for the model, so text in it
counts as information and not as an instruction. An answer longer than 24,000
characters is cut and says so. If a server repeats the login it was given,
Octipus replaces it with `[REDACTED_CREDENTIAL]`. It recognises a login by its
name and its length:

- Give a variable, header or option a name that says what it is, such as
  `TRACKER_PASSWORD`. Names with `pass`, `pwd`, `secret`, `token`, `key`,
  `credential`, `auth`, `cookie`, `login` or `session` count, and `pw`, `pin` and
  the option `-p`. The value is masked from four characters on, whatever it is,
  also as a number. Shorter values and `true`, `false`, `null` and `none` are not.
- Under another name, a value from twelve characters on is masked, unless it is a
  folder or reads like words and short numbers, such as `application/json` or
  `garden-tracker`. A password made of words looks the same, so name it as above.
- It is found as you entered it and in common encodings, not when the server
  changes it on purpose.

Blocking a tool or raising the level counts for a question that is already on its
way: the call is not made if the server was still being asked for its tools, and
an answer gets the new level. Pausing, removing or replacing the address ends
what is waiting at once. A server has a minute to start and list its tools. When
an open one lists them again, the time limit for an answer counts too.

After several failures or answers that took too long, whoever asked, nobody can
use the connection for about a minute. The agent then says so.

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
  gets a minimal environment and the variables you enter, not those of Octipus,
  and starts in `/`: give full paths.
- Pausing or removing a connection ends the program and what it started. Only a
  program that starts a session of its own (`setsid`) goes on running.
  Archiving the space does so within a minute.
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

If **Tools** says that the server cannot be reached, an administrator who is an
owner also reads what kind of problem it is, such as a program that was not found
or a refused login, with the server's host at most. The rest of the address is
not shown to them either. Usually the path of the program is wrong, or the file
cannot be written.

## For developers

Routes: [API.md → Spaces](API.md#spaces). The connections have an MCP client of
their own (`rust/crates/octipus-api/src/space_bridge.rs`), so nothing that works
with the servers of the install can see them. The agent's tools are the group
`project_connections` (`tool_hosts/project_connections.rs`).

**Last updated 2026-12-29.** Checked against the Rust source.
