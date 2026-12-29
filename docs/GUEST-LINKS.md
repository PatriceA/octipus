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

Only you, signed in to the app, can make or revoke a link: not an API token,
not an agent, and not an administrator acting as you.

## What a guest sees

The page `/guest/<token>` shows the chat's title and its messages: what you
wrote and what the agent answered. It looks for new messages every few seconds.
It never shows:

- tool calls, tool output or files;
- the agent's thoughts, system messages or internal notes;
- settings, models, the workspace, or who you are.

The page loads no images from the chat and sends no referrer, so the link does
not reach other sites through it. Search engines are asked not to index it.

## A guest's message

Under the chat, a guest can leave a name (optional) and a message (up to
4,000 characters). A link holds at most 20 messages waiting for you.

When one arrives, the chat's header shows **1 guest message**. The button opens
**Guest links**, where each message offers:

- **Send**: it goes to the agent as your message, quoted and naming the guest
  ("Dana (a guest) wrote: …").
- **Edit first**: it is put into your message box, quoted, for you to change
  before you send it.
- **Dismiss**: it is dropped.

The owner's page checks for new guest messages every 20 seconds while a link is
live or a message waits.

## Which chats can be shared

Your own personal chats. These cannot be shared:

- chats in a shared space, since the link would keep giving a space's chat to
  someone who has left it;
- rooms;
- chats at protection level 3 or higher, or labelled secret
  ([PROTECTION-LEVELS.md](PROTECTION-LEVELS.md)).

Every read checks this again. A link stops working when the chat is moved to a
space or protected, when your account is turned off, when the link expires or
is revoked, or when guest links are turned off.

## Turning guest links off

The setting **`sessions.guestLinks`** (on by default) turns the feature off for
the whole server. Off, no link can be made, and the links already made stop
working. An operator can lock it in the managed policy file
([POLICY.md](POLICY.md)):

```toml
[settings]
"sessions.guestLinks" = false
```

## Limits

- Each address can read guest pages 60 times a minute and leave 10 messages a
  minute.
- A guest's message is text only.
- The guest page polls; it does not hold a live connection.

## API

| Request | Who | What |
|---|---|---|
| `GET /api/sessions/{id}/guest-links` | the chat's owner | `{ enabled, links, messages }`: live links (never the link itself) and the guests' waiting messages |
| `POST /api/sessions/{id}/guest-links` `{ hours? }` | the owner, signed in to the app | a new link: `{ id, path, url, expiresAt }`. `hours` is clamped to 1 minute … 24 hours (default 24) |
| `DELETE /api/sessions/{id}/guest-links/{linkId}` | the owner, signed in to the app | revokes the link |
| `POST /api/sessions/{id}/guest-messages/{messageId}` `{ status: "sent" \| "dismissed" }` | the chat's owner | decides a waiting message; the client sends a `sent` one through the chat |
| `GET /api/guest/{token}?after={messageId}` | anyone with the link | `{ title, expiresAt, messages, waiting }`: the latest 100 messages, or up to 200 after `after` |
| `POST /api/guest/{token}` `{ name?, content }` | anyone with the link | leaves a message for the owner |

A link that does not work is always the same `404`, whatever the reason.
