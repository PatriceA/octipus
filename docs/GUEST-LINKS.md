# Guest links

A guest link lets someone without an account read one of your chats, for at
most 24 hours. A consultant can show a client the work as it happens, for
example. The guest sees the chat's words as they come and can leave you a
message. Their message never reaches the agent by itself: it waits until you
send it on or dismiss it.

## Making a link

In the web chat, open **Session tools** (the ⋯ in the chat's header), then
**Guest links**:

1. Choose how long the link lasts: 1, 4 or 24 hours.
2. Click **Make a link** and copy it. **It is shown only once**: Octipus keeps
   only its hash, so it cannot show it again. Make a new one if it is lost.
3. Send it to your guest.

**Live links** lists each link with when it ends and when it was last opened.
**Revoke** ends one at once. A chat has at most five live links.

Only you, signed in to the app, can make, list or revoke links and read, send
or dismiss guests' messages: not an API token, not an agent, and not an
administrator acting as you.

## What a guest sees

The page `/guest/<token>` shows the chat's title and its messages: what you
wrote and what the agent answered. It looks for new messages every few seconds.
It never shows:

- tool calls, tool output or files, nor what Octipus adds that names them: a
  message of files only, `Attached file:` lines, the `Sources` footer, where a
  voice note is kept and what was said about an image that was not kept (also
  in the title). An answer that names a file in its own words is shown as is;
- what a monitor observed: its wake-ups and its notices (the agent's answer to
  a wake-up is an answer like any other);
- prompts you did not type, such as a routine's and its away digest (the
  agent's answer to one is an answer like any other). A routine's prompt stored
  by an earlier version carries no mark and is shown, unless it starts with the
  away digest;
- slash commands (`/models`, `/cost`, `/status` …) and their replies, nor a
  usage limit's refusal or a Companion report;
- the agent's thoughts, system messages or internal notes. In an answer,
  what `<think>`, `<thinking>` or `<reasoning>` tags enclose is left out, and so
  is everything before a closing tag that has no opening one, or after an
  opening tag never closed (if a closing tag stands inside such a block, what
  follows the last one is shown). A tag counts as only written about, and is
  ignored, when a backtick stands directly before and after it. Code blocks are
  no exception: a tag in one is treated like any other;
- settings, models, the workspace, or who you are;
- addresses that are keys: invite, form, calendar feed, public media and other
  guest links, artifact share tokens and the name in an artifact's address are
  replaced by `[removed]` in messages and the title. A key is known by its
  shape and the address it stands in, so a file path such as
  `app/forms/registration_form.rb` is shown (a title may be cut off, so the
  start of a key that ends it is removed too); a key written by itself, or
  altered, is not recognised. Other secrets written in the chat's words are
  shown as written.

The page loads no images from the chat and sends no referrer, so the link does
not reach other sites through it. Search engines are asked not to index it.

## A guest's message

Under the chat, a guest can leave a name (optional, up to 60 characters) and a
message (up to 4,000 characters of text; every kind of line break is kept as
an ordinary one, and other control characters are refused). Most characters
that show as nothing or reorder the text are taken out of the name and the
message: zero-width spaces, direction overrides and isolates, Unicode tags and
runs of invisible characters. Those that writing needs stay, one at a time:
joiners (Persian, Indic scripts, emoji), variation selectors, direction marks
and the flags of England, Scotland and Wales. This does not make a message
free of hidden content: a small amount of data can still be carried by the
characters that stay, so send a guest's message to the agent only if you trust
who has the link. A link holds at most 20 messages waiting for you.

When one arrives, the chat's header shows **1 guest message**. The button opens
**Guest links**, where each message offers:

- **Send**: it goes to the agent as your message, every line quoted, after a
  fixed opening that names the guest: `A guest ("Dana") wrote:`. A guest's
  words never start the message, so a name or message such as `/clear` is
  never read as a chat command. If the chat cannot take the message just then,
  it is put into your message box instead.
- **Edit first**: it is put into your message box, quoted, for you to change
  before you send it.
- **Dismiss**: it is dropped.

The owner's page checks for new guest messages every 20 seconds while a link is
live or a message waits.

## Which chats can be shared

Your own personal chats. These cannot be shared:

- chats in a shared space, since the link would keep giving a space's chat to
  someone who has left it;
- rooms, a group channel's conversation (a Telegram group, for example) and a
  remote space's room, since their words are not only yours;
- Companion's own supervisor chat and its maintenance sessions;
- chats at protection level 3 or higher, or labelled secret
  ([PROTECTION-LEVELS.md](PROTECTION-LEVELS.md)).

Every read checks this again: a link works only while the chat can be shared,
your account is on and guest links are on. A level raised by what the agent is
reading counts at once, before it is stored. If the chat is moved to a space or
protected, the link answers nothing; it works again if that is undone before it
expires. **Revoke** a link to end it for good. Expired and revoked links never
work again.

## Turning guest links off

The setting **`sessions.guestLinks`** (on by default) turns the feature off for
the whole server. Off, no link can be made, and the links already made answer
nothing until it is on again. An operator can lock it in the managed policy file
([POLICY.md](POLICY.md)):

```toml
[settings]
"sessions.guestLinks" = false
```

## Limits

- Each address can read guest pages 60 times a minute and leave 10 messages a
  minute.
- A guest's message is text only, in a request of at most 64 KiB.
- The guest page polls; it does not hold a live connection.
- A message is cut at 40,000 characters and a read holds at most 500,000 bytes
  of text. A first read leaves the oldest messages out; a later one gives the
  oldest new ones first, and the next read goes on from there.

## API

| Request | Who | What |
|---|---|---|
| `GET /api/sessions/{id}/guest-links` | the owner, signed in to the app | `{ enabled, links, messages }`: live links (never the link itself) and the guests' waiting messages |
| `POST /api/sessions/{id}/guest-links` `{ hours? }` | the owner, signed in to the app | a new link: `{ id, path, url, expiresAt }`. `hours` is clamped to 1 minute … 24 hours (default 24) |
| `DELETE /api/sessions/{id}/guest-links/{linkId}` | the owner, signed in to the app | revokes the link |
| `POST /api/sessions/{id}/guest-messages/{messageId}` `{ status: "sent" \| "dismissed" }` | the owner, signed in to the app | decides a waiting message; the client sends a `sent` one through the chat |
| `GET /api/guest/{token}?after={messageId}` | anyone with the link | `{ title, expiresAt, messages, waiting }`: the latest 100 messages, or up to 200 after `after` (the latest again if that message is gone); at most 500,000 bytes of text in all |
| `POST /api/guest/{token}` `{ name?, content }` | anyone with the link | leaves a message for the owner |

A link that does not work is always the same `404`, whatever the reason.
