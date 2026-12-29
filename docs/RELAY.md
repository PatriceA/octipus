# Hosted relay

The hosted relay is an optional service at `https://relay.octipus.cc` that
does a few things a self-hosted Octipus behind a home router cannot do on its
own. It is off by default. Everything Octipus does without it keeps working,
and the direct setup stays the alternative for each feature: your own
Telegram bot token, your own Firebase service account for mobile pushes, and
your own tunnel or reverse proxy for webhooks.

The relay is invite-only for now.

## What it does

Octipus always dials out to the relay; nothing on your side needs an open
port or tunnel software. Messages for your install wait in a queue at the
relay, and Octipus fetches them with a long-running HTTPS request.

| Feature | Setting | State |
|---|---|---|
| Enrollment and the message queue | Settings → Connections → Relay | available |
| Shared Telegram bot, no BotFather setup | `relay.telegram` | available |
| Pushes to the official mobile app without your own Firebase project | `relay.push` | available |
| A public address for webhooks (GitHub, WhatsApp, Teams, …) without a tunnel | `relay.ingress` | coming |

The switches are on the Relay settings page. Turning on one that is marked
"coming" has no effect yet.

## What the relay sees

- **Routing data.** Which install a message is for, its kind and when it
  arrived. The relay logs install ids and message kinds, never message
  bodies.
- **Message contents, briefly.** Chat platforms have no end-to-end option for
  bots: Telegram and Slack already see every message, and a relay in the
  middle sees the text of the messages it forwards. Webhook bodies pass
  through unchanged, and your install still checks their signatures. A
  message is stored only until your install has fetched it, and deleted after
  24 hours if it never does.
- **Push notifications** carry no answer content: only that something is
  waiting for you.

The relay stores a hash of your install's token, never the token itself. The
token is kept in your install's vault as the system secret `relay_token`.

## Delivery

Each message for an install gets the next number in that install's
sequence. Octipus fetches messages in order and acknowledges a message only
after it has handled it, by passing its number on the next fetch; only then
does the relay delete it. Delivery is therefore at least once: after a crash
between handling and acknowledging, a message comes again, and handlers skip
numbers they have already seen. A message of a kind this version of Octipus
cannot handle stays at the relay, and everything after it waits, until an
update handles it or the relay drops it after 24 hours. If the relay's
database is restored from a backup, Octipus notices that its position is
ahead of the relay and starts again from the beginning of the queue.

The relay address must start with `https://`, because Octipus sends its
token there; plain `http://` is accepted only for `localhost`, or for any
address when the server runs with `OCTIPUS_RELAY_ALLOW_HTTP=1` (for testing a
relay on your own network).

## Telegram

The relay runs one official bot. Users link their own chats from Octipus
(Link account → Link with the Octipus bot), and the relay then forwards each
linked chat to the install it is linked to. See
[CHANNELS.md → Telegram through the hosted relay](CHANNELS.md#telegram-through-the-hosted-relay)
for the user's side.

- **Exclusive with an own bot.** `relay.telegram` is ignored while
  `telegram.botToken` is set. The switch takes effect after a restart.
- **Same adapter.** Octipus runs its normal Telegram adapter against the
  relay's address with its relay token in place of a bot token. The relay
  answers the few Bot API methods that adapter uses (`getMe`, `getUpdates`,
  `getFile`, file downloads, `sendMessage`, `sendChatAction` and the five
  media uploads). Every other method answers Telegram's own 404 error.
- **Isolation.** A send to a chat that is not linked to the calling install
  is refused with Telegram's 403 error, only the parameters the adapter uses
  are passed on, and a file can be downloaded only by the install whose
  `getFile` returned it.
- **Limits.** Telegram allows about 30 messages a second per bot and one a
  second per chat, shared by every install on the relay; the relay does not
  enforce the bot-wide limit. Each install may send 20 messages a minute by
  default (`limits.telegram_per_min`); beyond that the relay answers 429 with
  `retry_after`, like Telegram. At most 900 Telegram messages wait for an
  install (`limits.telegram_depth`); past that, and while an install is
  disabled, new messages are dropped and the chat is told once an hour that
  the install is not picking up messages. Link and unlink notices are never
  dropped for depth. An install may hold 20 open link tokens.
- **Linking needs a YES.** `/start <token>` names the install and the
  account that made the link and asks the chat to reply YES within 10
  minutes; only then is the token spent and the chat routed. A spent,
  unknown or expired link always answers that it expired.
- **Unlinking.** `/unlink` in the chat removes the link at the relay and the
  binding in Octipus. Unbinding the chat in Octipus calls
  `DELETE /v1/telegram/chats/<chat id>`, so the relay stops forwarding it.

Telegram updates and the relay's own messages share the install's queue.
The adapter's `getUpdates` reads only Telegram rows and acknowledges them
through its `offset` (the update id is the row's number); the install's
poll of `/v1/poll` skips Telegram rows and never acknowledges them. Neither
consumer waits behind the other's rows. Rows nobody fetches are deleted after
24 hours, Telegram rows included.

Relay operators set the bot token in `TELEGRAM_BOT_TOKEN` or in a file named
by `TELEGRAM_BOT_TOKEN_FILE`. Without it, the Telegram routes answer 404.
Only one process may poll a bot at a time: an install that runs its own
Telegram adapter with the relay's bot token, a second relay, or a webhook set
on the bot makes Telegram answer 409, and the relay logs that. The install's
relay token is part of the `/tg/bot<token>/…` paths, as Telegram's own bot
token is; the relay does not log request paths, and nothing in front of it
may log them either (cloudflared does not by default).

## Enroll

1. Get an invite code from the relay operator.
2. As an administrator, open Settings → Connections → Relay.
3. Paste the code and select Enroll. An invite works once.

The page then shows the install's id at the relay and when it last fetched
its queue. To use a different relay, change `relay.url` (Advanced
configuration, category `relay`) before enrolling; an enrolled install keeps
using the address it enrolled with.

The same works over the API:

```bash
curl -X POST -H "Authorization: Bearer $TOKEN" -H 'Content-Type: application/json' \
  -d '{"invite":"<code>"}' https://octipus.example/api/admin/relay/enroll
curl -H "Authorization: Bearer $TOKEN" https://octipus.example/api/admin/relay
```

## Mobile pushes

With `relay.push` on, an enrolled install sends notifications for the
official Octipus mobile app through the relay, which holds the service
account of the app's Firebase project. The app registers its device token
with your install exactly as before; your install then calls the relay's
`POST /v1/push` once per device token, and the relay forwards it to Firebase
Cloud Messaging.

The relay is only a fallback: an own Appwrite push setup or an own Firebase
service account in the vault always wins, and the relay is not called. When
Firebase reports a device token as no longer registered, the relay says so
and your install deletes the token, as it does with an own service account.

Limits per install: 300 pushes an hour (the operator can change this; the
count is kept per relay process and starts over when the relay restarts), a
title of at most 200 characters, a body of at most 1000 characters and at
most 3 KiB of data. A push over a limit is refused, never silently dropped.

What the relay sees: the relay operator and Google see each push's title and
body in transit, which for Octipus means a chat's title. Neither is logged
or stored by the relay, and neither is the device token. Pushes carry no
answer content, and approval pushes sent through the relay carry only the
chat title, not the tool call that waits for approval (with an own Firebase
or Appwrite setup they still show it).

Device tokens are bound to installs. FCM device tokens are not secrets in
the strict sense: anyone who learns one could otherwise use the relay to
push to that phone. The relay therefore records which install first pushed
to a token (as a SHA-256, not the token) and refuses pushes from any other
install with 403. The binding ends when Firebase reports the token as
unregistered, when the install leaves the relay, or after 30 days without a
push to it. A phone that is paired with a second install on the same relay
gets pushes from that install only once the first binding has ended.

When `relay.push` is on and the install is enrolled, the install tells the
app that push is configured. It may still not deliver, for example when the
relay has no service account; the install's log then says why.

Relay operators turn push on by pointing `FCM_SERVICE_ACCOUNT_FILE` at the
service-account JSON of the app's Firebase project (a role with only
Firebase Cloud Messaging rights is enough). Without it, `POST /v1/push`
answers 404.

## Leave

Select Leave on the Relay page and confirm (or `POST /api/admin/relay/leave`).
Octipus asks the relay to delete the install with everything queued for it,
then deletes the token from the vault. When the relay cannot be reached, the
token is deleted here anyway and the page says so with the install's id: the
install stays registered at the relay until its operator removes it
(`octipus-relay delete <id>`), and anything still queued for it is dropped
after 24 hours.

If the relay operator disables your install, the page says so and Octipus
keeps retrying once a minute.

## Turning it off for good

An operator can forbid the relay in the [policy file](POLICY.md):

```toml
[disable]
relay = true
```

With it, enrolling is refused, an existing enrollment is not used, and the
Relay page says why.
