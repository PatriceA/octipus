# Guest links

A guest link lets someone without an account read one of your chats for 24
hours, and leave you a message. It is for showing a client or a colleague where
a piece of work stands without giving them access to anything else.

## Making a link

Open the chat, then **Session tools → Share → Create a link for 24 hours**. Copy
the link then: it is not shown again. The same panel lists the links that still
work, when each was last opened, and turns them off.

Only you, signed in as yourself, can make a link to your chat. An API token, an
agent or an admin acting as you cannot. The API is
`GET`/`POST /api/sessions/{id}/guest-links` and
`DELETE /api/sessions/{id}/guest-links/{linkId}`.

## What the guest sees

**Anyone who has the link can read it**, without signing in:

- the chat's title (none, if it was named after files you sent);
- the text of your messages and the assistant's answers, including ones written
  after you made the link. Older messages are left out past the newest 200.

The assistant's answers are its own words, so they can quote files, mail and
other things it read for you. Read the chat before you share it.

They do not see tool calls, their arguments or output, system prompts, memory,
attached files, where a voice note is kept, what a model saw in an image, the
sources list under an answer, commands such as `/model` and
their replies, or your other chats. Addresses that are a key in themselves (an
invite, media, form, calendar or artifact link, or another guest link) are
removed from the text and the title. A token written on its own, without its
address, is not recognised.

A link stops working when 24 hours have passed, when you turn it off, when the
chat is deleted, and while the chat may not be shared:

- it is protected: [level](PROTECTION-LEVELS.md) 3 or higher, or it holds
  secrets;
- it is in a shared space, a room, a group chat of a channel, or the
  Companion's supervisor chat;
- your account is deactivated.

## Messages from a guest

What a guest writes waits above your chat's message box. Nothing reaches a model
until you press **Send to the assistant**; **Dismiss** throws it away. You get
one notification when the first message of a batch arrives.

Characters that show as nothing or change the reading direction are removed
from a guest's message, so that you read what the assistant would read; an
emoji made of several may show as its parts.

A sent message is a normal turn of yours: it uses your model, your tools and your
permissions, and you answer its permission questions. It starts with "Message
from a guest …", so the assistant and you can tell it from your own words.
Read it as you would a message from a stranger before you send it, especially
where tools run without asking. The guest sees the answer.

Turning a link off keeps the messages that already wait.

## Limits

| | |
|---|---|
| Lifetime of a link | 24 hours |
| Links that work at the same time, per chat | 10 |
| Waiting messages, per chat | 10 |
| Length of a guest message | 4000 characters |
| Messages through one link | 5 a minute |
| Guest requests from one address | 120 a minute |

## The address

The link is `<your Octipus>/guest#<token>`. The token is 256 random bits; the
server keeps only its SHA-256. A browser does not send the part after `#` to a
server, so it is not in access logs or referrers; the page sends it to the API
in the `x-octipus-guest` header. The guest page and its API answers ask search
engines not to index them and send no referrer.

The guest has to reach your Octipus. On a computer at home or in an office
network, the link only works inside that network. Over `http://` others on the
network can read it; put Octipus behind HTTPS before you send links outside.
Set the public address (`oauth.publicUrl` or `PUBLIC_URL`) when people reach
Octipus at another address than you do.

## Turning guest links off

An operator can turn them off for the whole installation in the
[policy file](POLICY.md):

```toml
[disable]
guest_links = true
```

Links that exist stop working, and none can be made.
