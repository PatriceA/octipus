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
| Shared Telegram bot, no BotFather setup | `relay.telegram` | coming |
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

Limits per install: 300 pushes an hour (the operator can change this), a
title of at most 200 characters, a body of at most 1000 characters and at
most 3 KiB of data. A push over a limit is refused, never silently dropped.
The relay does not log device tokens, titles or bodies, and Octipus pushes
carry no answer content, only that something is waiting.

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
