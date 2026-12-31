# Project connections

A shared project often works with a system outside Octipus: a tracker, a
database, a tool of your own. A **connection** is an MCP server that you add to
a [shared space](SPACES.md). The agent of every member can then read from it
through the Octipus that hosts the space, each on the member's own model.
Members need no login of their own and are not shown the address or the login.

Nothing is changed there without a person: the agent **proposes** a change, an
owner or editor approves it, and then Octipus makes exactly the approved calls.

Personal workspaces have no connections yet; use an
[MCP server of the install](MCP-INTEGRATION.md) there. Members who joined from
their own Octipus cannot use them yet either.

## Who may do what

| | Who |
|---|---|
| Add a connection, or replace its address or login | an administrator of the Octipus who is also an owner of the space |
| Release and block tools, rename, set the protection level and the time limits, pause, remove | an owner of the space |
| See the connections and the released tools | every member except guests |
| Read through them and propose changes, by asking the agent | owners, editors and commenters |
| See the proposed changes and the log | every member except guests |
| Approve, return or reject a change, and clear up an unclear one | owners and editors, signed in themselves; also for their own changes, which are marked |
| Withdraw a waiting change | whoever proposed it |
| Stop an approved change that has not started | whoever proposed it, owners and editors |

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
- An owner releases a tool for **proposing** if it changes something. The agent
  cannot run it, only [propose a change](#proposed-changes) with it. Choose there
  which reading tool checks the entry.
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
  reads on behalf of the member who posted the question, but proposes nothing in
  their name.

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

## Proposed changes

1. A member asks their agent for a change. The agent prepares the complete calls
   on that member's model and files them. The arguments must fit the tool's
   description; mistakes go back to the agent. Octipus reads the entry with the
   tool the owner chose and keeps what it looked like.
2. Nobody can change what was filed. Owners and editors get a notification that names
   the member whose agent proposes it.
3. An owner or editor opens **Changes** (Space settings → Connections → Proposed
   changes, or the notification). They see exactly what will be sent, how the entry
   looked, and, below that, the reason in the agent's words. Everything is on
   the page in full; hidden characters and long gaps are written out. They **approve**, **return** it with a comment, or **reject** it.
   The first decision counts. To change a proposal, ask the agent for a new one.
4. Octipus makes the approved calls, without any model, in order and one change at a
   time per connection. Before each call it looks again:

   | It stops the change if | |
   |---|---|
   | the entry | was changed since, by anybody |
   | the requester | may no longer use agents in the space |
   | the approver | is no longer an owner or editor |
   | the tool or its check | was blocked or released again, or is no longer the version that was released |
   | the connection | was removed, set up again, or set to a lower protection level than the change has |
   | the server | cannot be reached, or several calls in a row failed. The change does not wait for it; ask the agent for a new one once it is back |

   The first call that fails ends the change. Calls that were made stay made; the
   page shows which.
5. The requester gets a notification, and their agent learns the result with their
   next message in the same conversation. The log keeps every change with who
   proposed and who approved it.

**Unclear.** If a call was sent and no answer came (it took too long, the
connection was paused, Octipus was restarted), nobody knows whether it was done.
The same holds for an error that does not come from the tool itself, such as one of
a gateway in front of the server. Only an error that says that the request was not
understood counts as failed, and an answer of the tool that says so.
**Failed** does not prove that nothing changed: a tool can do a part and then
answer with an error. Look in the system itself if it matters.
Octipus never sends it again by itself. The change is marked as unclear and the
other changes of that connection wait. An owner or editor looks in the system
itself and notes on the page whether it was done. The requester gets a notification,
and their agent learns it too.

**Times.** A change waits a week for an answer; an owner sets 1 to 720 hours under
**Edit**. While a connection is paused, approved changes wait until it is on again,
at most an hour after the approval. No call is sent later than that, also after a
restart of Octipus. The hour also runs while an approved change waits behind an
unclear one, so clear that up soon. A member can have 20 open changes for a
connection.

What to know:

- Without a check nobody notices that the entry was changed in the meantime. The
  page warns about it.
- The check happens right before the call, not together with it. If somebody changes
  the same entry in that moment, their change can still be lost.
- What the entry looked like and what the server answered is stored in the log for
  every member except guests, until the space is deleted.
- A change can only be approved by somebody who is signed in. An API token or an
  agent cannot do it.
- A member's own coding agent login is only used for that member. After the approval
  no model and no such login takes part.

## Protection level

You choose a [protection level](PROTECTION-LEVELS.md) from 1 to 4 when you add a
connection. It says how sensitive the answers are. A conversation that has read
through a connection is raised to that level; with protection levels on, it
continues only on models allowed for it. The other way round, a conversation
with better protected content cannot ask a connection of a lower level, because
the question leaves Octipus.

A proposed change has the level of the conversation it was prepared in or that of
the connection, whichever is higher. What the system answers has the level the
connection has at that time, also if it is lowered or removed later. An agent that
reads the change raises its own conversation to the highest of them. Members see it on the page whatever its level is.
If proposing raises a conversation so far that a running CLI agent may get nothing
more of it, the change is filed all the same; the agent only learns that the call
ran. The page shows the change.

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
3. Open **Tools**. Release `list_entries` and `get_entry` for reading. Then release
   `update_entry` and `slow_update` for proposing: `get_entry` is suggested as the
   check, with `id` from `id`. Leave the other two blocked.
4. Invite the second account as an editor and let it join.
5. In both accounts, switch to the space, open a chat and ask: "Which plants do
   we have, and when was the basil last watered?" Both get the answer, each
   from their own model.
6. In one account, ask: "The basil was watered today, please note that." The agent
   says that it proposed a change. `/tmp/plants.json` is as it was, and
   `/tmp/plants.json.log`, where the practice server notes every call, has no
   `update_entry`.
7. The other account has a notification. Open it, compare what is sent, and choose
   **Approve and run**. The entry changes, and the log has the call once.
8. In the first account, write "Is it noted now?" in the same chat. The agent knows
   the result.
9. Ask in both accounts for a different note on the same plant, so that two changes
   wait. Approve both: the first runs, the second is stopped, because the entry was
   changed after it was proposed.
10. Ask for a change "with slow_update" and approve it. That tool changes the entry
    and never answers. After the time limit (a minute; 5 seconds are enough, under
    **Edit**) the change is unclear. Another approved change waits until you have
    noted on the page what happened.
11. Remove the connection when you are done, and delete the two files.

If **Tools** says that the server cannot be reached, an administrator who is an
owner also reads what kind of problem it is, such as a program that was not found
or a refused login, with the server's host at most. The rest of the address is
not shown to them either. Usually the path of the program is wrong, or the file
cannot be written.

## For developers

Routes: [API.md → Spaces](API.md#spaces). The connections have an MCP client of
their own (`rust/crates/octipus-api/src/space_bridge.rs`), so nothing that works
with the servers of the install can see them. The agent's tools are the group
`project_connections` (`tool_hosts/project_connections.rs`). Proposed changes are in
`connection_changes/`: `filing.rs` stores them, `mod.rs` decides, `runner.rs` runs
them. Triggers in the database refuse another content or a way back.

**Last updated 2026-12-29.** Checked against the Rust source.
