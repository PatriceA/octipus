# Project home and settings

Open the Octipus mark in the dock or press Ctrl+K (Cmd+K on Mac) to
search for a page, session or setting. The desktop offers a new or unfinished
session, a recent conversation and Today when available. **Project home** shows
the Companion conversation and your threads. Shared and remote workspaces respect the
current space and its permissions.

**Start a chat** opens an empty conversation. Type or attach a file there and
check your draft before sending. Use **Development options** to choose a project
for a new conversation. An unsent session appears as **Continue your draft**.
When work is waiting, **Needs you** opens Today with requests from across your
personal workspaces.

Use the window placement controls to preview a position before committing.
On smaller screens the window switcher keeps other views available.
Notes uses the width of its own window to switch between the list and editor.
Settings and Administration let you search directly or browse one group at a time.

## Smaller windows

- Mail switches between the message list and reader. Use Back to the list to
  return to your inbox. The composer stays inside its window.
- Calendar uses Agenda when a desktop window is too narrow for Week or Month.
  Widening the window restores that view. Phones start in Day.
- Contacts and Cases use a list and a detail view. In a narrow window, close
  the detail view to get back to the filtered list.
- On Models, search by name, provider or model ID. Filtering leaves assignments
  and the fallback model unchanged.
- Rooms opens the Work panel beside the conversation when space allows. In a
  narrow room, open **Room panel** and press Escape to return to the conversation.
- Run history lets you hide a pending agent request. Hiding keeps the request
  running. Reopen **New Agent** to check its status.
- Filter Topic assignments by topic or assigned model. Clearing the filter
  restores any edits you have yet to save.
- In Memory, **Source and history** reveals the original wording and past changes.

## Project home

A personal workspace other than your default one opens on its project home: the
Companion conversation, and your threads next to it. On a phone these are two
tabs. The default workspace keeps its desktop; its project home is one link away.

**Workspace setup** on the project home, or "set up …" in the workspace list, has the
workspace's [instructions, repositories](MULTI-REPO.md#instructions-and-repositories-of-a-workspace)
and [models](MODEL-ROUTING.md#models-of-a-workspace). **Skills** at the end of the
project home lists the [skills used in this workspace](skill-selection.md#skills-of-one-workspace).

A **thread** is a Companion goal with all its sessions, a light thread, or one of
your own chats in this workspace that belongs to no goal. The threads therefore
also work with Companion off. The first rule that matches decides the group:

| Group | When |
| --- | --- |
| Done | You marked the light thread done, the goal is completed or cancelled, or the chat is completed |
| Needs you | A request or question waits, the last run failed, a plan step is blocked, or Companion needs a decision |
| Working | An agent or pipeline runs, or an instruction waits for its turn (shown as **Queued**, with the reason) |
| Paused | You paused it, or its last run was stopped, also when Companion had started that run |
| Ready for review | The last run of a goal or light thread finished after you last reviewed it |
| Idle | Everything else |

A **light thread** is one task in its own session, without an outcome or criteria.
Start one yourself, also with Companion off, or tell Companion what you want: it
starts one thread for each independent task in your message. It can do so only
with supervision on, at Coordinate or Repair.

- Only you mark a light thread done. That is refused while work is queued or
  running, or when a run finished after the result you saw.
- Cancelling one drops its queued work and stops its running turn.
- If it never started, for example because Companion's settings changed, the list
  says why.
- Give it an outcome and criteria to make it a goal. It then completes only with
  evidence, like every goal. If its work has already started, tell its session the
  criteria.

Its session is not pinned. The cleanup leaves it alone while the thread is open;
after that it ages like any chat. A light thread that becomes a goal gets its
session pinned.

**Mark reviewed** says you have seen the results of a goal or light thread. A run that finishes later
puts it back under Ready for review. Chats have no such mark: a finished chat is
Idle. A finished run never means that the work is done; only you or a verified
goal decide that.

Write to Companion in the box under the conversation. Enter sends, Shift+Enter
starts a new line. The message leaves the box at once. If Companion could not
take it, the text comes back with the reason. After a lost connection you can
send the same text again; it does not run twice. **Save for later** makes a to-do
of the text instead. If saving fails, the text stays.

With Companion off, choose a model and **Coordinate** to start. Companion then
also checks in the background, within the daily token limit that the card shows. A
permission to repair that you gave before is kept. See
[Companion supervision](COMPANION-SUPERVISION.md).

A thread's title opens the session that put it in its group. When the goal itself
decided, such as a decision it needs, the title opens the goal.

The list refreshes every 30 seconds and when work changes. If a refresh fails,
the device is offline or the list is older than 90 seconds, the last list stays
with its time and a **Retry**. It first shows up to 50 goals and 50 chats. Goals
that need you come first, then results to review, work under way and the latest
activity. **Show more threads**, **View all sessions** and **All goals** lead to
the rest. Technical details are in the [API reference](API.md#companion-threads).

Shared spaces have no project home; they link to their rooms and to-dos.

Text that you did not send stays in the box of its workspace when you open another
page or workspace. Sending, saving for later and signing out clear it, and so does
a reload, as for the drafts of a chat. With Companion off, the box takes ideas for
your to-dos; they are kept apart from messages to Companion until you turn it on.
A message whose connection is lost comes back to the box. Sending it again does not
run it twice, and it leaves the box when its answer arrives.

## Switching workspaces

The button in the header names the workspace you are in. A number on it counts the
threads that need you in your other workspaces. It opens a list with the workspaces
you used last in this browser first, and how many threads need you or are working
in each. Shared spaces have no such counts. Rename, transfer and create are below
the list. If the counts cannot be read, the list still switches.

Press Ctrl+Shift+O (Cmd+Shift+O on Mac) to open it with the search field ready,
also while you write. The arrow keys move through the list, Enter opens the first
match and Escape closes it. The launcher finds workspaces by name too.

A link to a session opens in the session's workspace. If that is not the selected
one, Octipus switches first and says so. This also holds for notifications,
requests, the desktop tray, quick ask, a reload and the browser's Back button. A
link to something you cannot open says so and leaves your workspace as it is. If the
server cannot say where a session is, the page says that and offers another try.

**Deleting a workspace.** Select it and choose "delete …" below the list. The
dialog counts what is deleted, lists what stays and says what is running. Type the
name of the workspace to agree. Running work is stopped, then everything that
belongs only to this workspace is deleted, and you go on in your default
workspace. This cannot be undone. No Git repository is deleted, also none in the
workspace's own folder. The dialog lists each with its path, and says so when it
could not look at every file.

If something was added meanwhile, the dialog shows the new list and asks again. If
agents keep changing it, choose "Stop the work only" first. You can close the
dialog while the workspace is being deleted; a message says how it ended. If work
does not stop, the workspace stays. Work that a schedule of this workspace does in a
chat of another one is stopped too; the rest of that chat goes on. Its worktrees go
with the files in them that Git ignores. Files that could not be removed are listed at
the end of the workspace list. Your default workspace cannot be deleted. The
[API reference](API.md#deleting-a-workspace) lists every kind.

## Navigation and page language

The shared application uses a light work canvas, an ink navigation rail, clear
filled selection, distinct Companion highlighting, restrained panels, and human
reading typography. Commands, paths, and technical material retain monospace.
Headers, status badges, and dialog surfaces use the same language across pages.
Page transitions no longer fade every navigation as if opening a landing page.

Daily destinations stay visible. Supporting sections open only when the user
chooses, and their open state and sidebar width persist across page changes and
reloads. A closed section containing the current page remains highlighted.
Configuration has an anchored Settings entry. Existing module visibility and
admin restrictions remain in effect.

## Settings ownership

Settings opens with search and six groups:

- You & your workspace
- Companion & automation
- Models & knowledge
- Connected accounts
- Machines & access
- System

`web/components/settings/settings-map.ts` is the destination map used by search
and cards. Search recognizes aliases such as `gh`, `oc`, `email`, and
`heartbeat`. A detail section has a stable `?tab=…` URL and a return to All
settings. Existing detail URLs remain supported, with module/admin visibility
applied before rendering a panel.

Workspace folder controls live in Machines & access → Workspace folders.
Accounts & services links to that destination and Environments & Access instead
of repeating folder and CLI controls. Profile and system health have separate
destinations. Advanced configuration is available under System rather than being
the everyday settings interface. Dedicated model, topic, skill, permission, and
other configuration pages remain reachable from the map and retain their URLs.

Usage accounting, spend budgets, and provider health move off Home into their
Settings destinations. The old `/#budgets` address redirects to Settings → Usage
& budgets. The detailed away digest is retained as an optional visit summary on
Activity, loaded only after expansion. Home shows only a short, closable daily
brief, at the first use of the day or after three hours away.

## Validation

API tests cover each thread group and which rule wins, pending requests,
reviewing, isolation between users and workspaces, limits, and that the answer of
`GET /api/sessions/desk` is unchanged. Browser tests cover the project home on
desktop and phone, in light and dark, with Companion off, and its loading, empty,
failed and stale lists, next to settings discovery and the existing page flows.

## Appearance

Open **Settings → Personal → Appearance** and choose a preview under **Workspace theme**. Ocean is the default. Full Pink, Pixel City, Fire and Jade Forest each have their own wallpaper, colors, typography and window shapes. Basic uses a plain black or white background, monospace headings and muted highlights. The change takes effect immediately. Choose Ocean again to restore the original look. Your companion keeps its own appearance.

Choose **Light**, **Dark** or **Follow device** under **Display mode**. The sun or moon in the top bar switches modes without changing the preset. Follow device tracks operating system changes.

Both choices are saved in this browser, apply before sign-in and update other open tabs. Select a theme separately on each device.

Session headers use a consistent reading font, a prominent conversation title and compact secondary environment, cost and skills controls. The repetitive spawned-agent strip has been removed; run details remain available in the activity views.

## Find work or get help

Use **Search work, pages and help** at the top of the desktop. Type at least two characters to find existing work, pages and guides. Try “connect Outlook” or “find last month's report”. Choose a Help result to read instructions without leaving your current page. Results depend on the workspace and your access.

Use the arrow keys to move through results, Enter to open one and Escape to close the list. The actions below the results can create a to-do or add text to today's note. Typing alone never creates anything.
