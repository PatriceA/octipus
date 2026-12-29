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
| Pushes to the official mobile app without your own Firebase project | `relay.push` | coming |
| A public address for webhooks (GitHub, WhatsApp, Teams, …) without a tunnel | `relay.ingress` | coming |

The switches are on the Relay settings page. Turning on one that is marked
"coming" has no effect yet.

## What the relay sees

- **Routing data.** Which install a message is for, its kind, its size and
  when it arrived. This is what the relay logs; it never logs message bodies.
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

## Leave

Select Leave on the Relay page (or `POST /api/admin/relay/leave`). Octipus
asks the relay to delete the install with everything queued for it, then
deletes the token from the vault. When the relay cannot be reached, the
token is deleted here anyway and the relay drops the install's queue after
24 hours.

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
