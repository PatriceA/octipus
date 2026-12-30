# Hosted relay

The hosted relay is an optional service at `https://relay.octipus.cc` that
does a few things a self-hosted Octipus behind a home router cannot do on its
own. It is off by default. Everything Octipus does without it keeps working,
and the direct setup stays the alternative for each feature: your own
Telegram bot token, your own Firebase service account for mobile pushes, and
your own tunnel or reverse proxy for webhooks.

The relay is invite-only for now. During this first phase it runs on a single
home server and may be unavailable at times; every feature also works with the
direct setup.

## What it does

Octipus always dials out to the relay; nothing on your side needs an open
port or tunnel software. Messages for your install wait in a queue at the
relay, and Octipus fetches them with a long-running HTTPS request.

| Feature | Setting | State |
|---|---|---|
| Enrollment and the message queue | Settings → Connections → Relay | available |
| Shared Telegram bot, no BotFather setup | `relay.telegram` | available |
| Shared Slack app, no own Slack app | `relay.slack` | available |
| Pushes to the official mobile app without your own Firebase project | `relay.push` | available |
| A public address for webhooks (GitHub, WhatsApp, Teams, …) without a tunnel | `relay.ingress` | available |

The switches are on the Relay settings page.

## What the relay sees

The [relay privacy page](https://octipus.cc/relay-privacy/) states the same
for people who do not read code.

- **Routing data.** Which install a message is for, its kind and when it
  arrived. The relay logs install ids and message kinds, never message
  bodies.
- **Message contents, briefly.** Chat platforms have no end-to-end option for
  bots: Telegram and Slack already see every message, and a relay in the
  middle sees the text of the messages it forwards. Webhook bodies pass
  through unchanged, and your install still checks their signatures. A
  message is stored only until your install has fetched it, and deleted after
  24 hours if it never does.
- **Push notifications** sent through the relay carry the chat's title and
  no answer content; approval pushes carry the chat title, not the tool call
  that waits. The relay operator and Google see the title in transit; the
  relay neither logs nor stores it (see [Mobile pushes](#mobile-pushes)).
- **Slack bot tokens.** The relay keeps the bot token of each linked Slack
  workspace, encrypted at rest, and deletes it when the workspace is unlinked,
  the app is uninstalled or its token revoked in Slack, or the install leaves
  the relay. Your install never sees it.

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

## Slack

The relay runs one Slack app. An administrator links one Slack workspace to
the install, and the relay then forwards that workspace's events and slash
commands to it. See
[CHANNELS.md → Slack through the hosted relay](CHANNELS.md#slack-through-the-hosted-relay)
for the install's side.

- **Exclusive with an own app.** `relay.slack` is ignored while
  `slack.botToken` is set. The switch takes effect after a restart.
- **Same adapter, no Socket Mode.** Octipus runs its normal Slack adapter
  with its relay token in place of a bot token. Events and slash commands
  reach the relay over HTTPS (the Events API), are queued for the install
  as `slack` messages shaped like Socket Mode envelopes, and arrive through
  the install's normal poll of `/v1/poll`. The adapter's Web API calls go to
  `/slack/api/<method>`; the relay sends them on to Slack with the
  workspace's bot token. Only the methods the adapter uses pass
  (`auth.test`, `users.info`, `chat.postMessage`, `chat.postEphemeral`,
  `chat.getPermalink`, `conversations.info`, `conversations.history`,
  `conversations.replies`, `files.getUploadURLExternal`,
  `files.completeUploadExternal`); every other method answers
  `{"ok": false, "error": "unknown_method"}`. Shared files are fetched
  through `/slack/file`, from `files.slack.com` only, without following
  redirects; an error, a redirect or an HTML page from Slack (for example
  when `files:read` is missing) answers `502`, and a file over 20 MiB `413`.
  Uploads and slash
  command answers go from the install straight to Slack's upload and
  `response_url` addresses, which carry no token.
- **Isolation.** One workspace links to one install, and one install has
  one workspace; linking another replaces the first and uninstalls the app
  from it. A call always uses the
  bot token of the caller's own workspace; an install without one gets
  `not_authed`, and a call naming another `team_id` is refused. Events of a
  workspace that is not linked are accepted and dropped, and slash commands
  there answer that the workspace is not linked.
- **Signed requests only.** Every request to `/slack/events` and
  `/slack/commands` must carry a valid `X-Slack-Signature` (HMAC-SHA256 with
  the app's signing secret over `v0:<timestamp>:<body>`) with a timestamp
  within five minutes; anything else answers `401`.
- **Linking.** Settings → Relay → Link Slack workspace opens a one-use link
  (15 minutes) on the relay. Its page names the install and the account
  that made it before it sends the browser to Slack's consent screen, so a
  link that reaches someone else cannot link their workspace without them
  seeing whose it becomes. A workspace linked to another install is refused
  until it is unlinked there. Organization-wide (Enterprise Grid) installs
  are not supported.
- **Unlinking.** Unlink Slack workspace calls `DELETE /v1/slack/team`: the
  relay deletes the route and the token and uninstalls the app from the
  workspace. Removing the app in Slack (`app_uninstalled`, or
  `tokens_revoked` for its bot token) deletes them too, unless the
  workspace was linked again after the event happened.
- **Which events are queued.** Only the event types the adapter handles:
  `message`, `reaction_added` and `reaction_removed`, plus slash commands.
  An event without an `event_id` is ignored.
- **Delivered once where possible.** The relay remembers the ids of the
  events it queued for an hour, so Slack's retries of an event it already
  took are not queued again. The install remembers the last 1000 envelope
  ids it handled, so a message the relay hands out again (after a crash
  before the acknowledgement) is skipped; after a restart of Octipus that
  memory is empty, and such a message can run twice.
- **When the install is not ready.** Octipus starts its relay poll before
  its chat adapters. A Slack message that arrives in between waits at the
  relay, with everything queued after it, until the Slack adapter has
  started. Once the adapters have started without Slack on the relay
  (`relay.slack` off, an own Slack app, or chat adapters turned off), Slack
  messages are dropped with a log line instead of holding up the queue.
- **Status.** The Relay page shows whether a workspace is linked (the
  adapter's `auth.test` through the relay answers); the Slack channel
  counts as connected only then. After linking a different workspace,
  restart Octipus so the adapter learns the new bot's id (it needs it to
  notice mentions in channels).
- **Limits.** At most 900 Slack messages wait for an install
  (`limits.slack_depth`); past that, and while an install is disabled, new
  events are dropped (Slack still gets `200`, so it does not retry). Slack's
  own rate limits apply per workspace, so installs do not share them.

Users still link their own Slack accounts with a link code (send `link` to
the app, or `/link`), as with an own app.

### Setting up the Slack app (relay operators)

1. At [api.slack.com/apps](https://api.slack.com/apps), select **Create New
   App** → **From an app manifest**, pick a workspace you administer (the
   app's home; it can be installed anywhere later), and paste the manifest
   below. Replace `relay.octipus.cc` if the relay has another address.
2. Under **Manage Distribution**, complete the checklist and select
   **Activate Public Distribution**, so other workspaces can install it.
3. Under **Basic Information → App Credentials**, copy the **Client ID**,
   **Client Secret** and **Signing Secret**.
4. On the relay host, store the secrets in files readable only by the relay,
   and create the token key:

   ```bash
   printf '%s' '<client secret>'  > slack_client_secret
   printf '%s' '<signing secret>' > slack_signing_secret
   openssl rand -base64 32        > slack_token_key
   chmod 600 slack_client_secret slack_signing_secret slack_token_key
   ```

   Keep `slack_token_key` with the database backups: without it the stored
   bot tokens cannot be decrypted, and every workspace must be linked again.
5. Give the relay these variables and restart it:

   | Variable | Value |
   |---|---|
   | `SLACK_CLIENT_ID` | the Client ID |
   | `SLACK_CLIENT_SECRET_FILE` | path of `slack_client_secret` |
   | `SLACK_SIGNING_SECRET_FILE` | path of `slack_signing_secret` |
   | `SLACK_TOKEN_KEY_FILE` | path of `slack_token_key` (32 random bytes, base64) |

   With none of them set, Slack is off and the Slack routes answer 404. With
   only some set, the relay refuses to start. The start line logs
   `slack=true` when Slack is on.
6. Back in the app settings, open **Event Subscriptions**. Slack verifies
   the Request URL as soon as the relay answers with the signing secret
   (the manifest sets it; select **Retry** if it shows an error from before
   the restart).

The manifest:

```yaml
display_information:
  name: Octipus
  description: Your self-hosted Octipus assistant in Slack
features:
  app_home:
    home_tab_enabled: false
    messages_tab_enabled: true
    messages_tab_read_only_enabled: false
  bot_user:
    display_name: Octipus
    always_online: true
  slash_commands:
    - command: /link
      url: https://relay.octipus.cc/slack/commands
      description: Get a code to link your Slack account to Octipus
      should_escape: false
    - command: /steer
      url: https://relay.octipus.cc/slack/commands
      description: Steer the running Octipus turn
      usage_hint: "[instruction]"
      should_escape: false
oauth_config:
  redirect_urls:
    - https://relay.octipus.cc/slack/oauth/callback
  scopes:
    bot:
      - channels:history
      - channels:read
      - chat:write
      - commands
      - files:read
      - files:write
      - groups:history
      - groups:read
      - im:history
      - im:read
      - mpim:history
      - mpim:read
      - reactions:read
      - users:read
settings:
  event_subscriptions:
    request_url: https://relay.octipus.cc/slack/events
    bot_events:
      - app_uninstalled
      - message.channels
      - message.groups
      - message.im
      - message.mpim
      - reaction_added
      - reaction_removed
      - tokens_revoked
  org_deploy_enabled: false
  socket_mode_enabled: false
  token_rotation_enabled: false
```

The scopes must match what the relay asks for in its install link
(`SCOPES` in `rust/bin/octipus-relay/src/slack.rs`); a scope missing from
the app makes Slack refuse the install with `invalid_scope`. Interactivity
stays off: the adapter uses no buttons or other block actions. Token
rotation must stay off, because the relay stores the bot token it gets at
install and does not refresh it.

## Webhooks

With `relay.ingress` on, an enrolled install gets a public address at the
relay, `https://relay.octipus.cc/in/<slug>`, where `<slug>` is a random
128-bit name. Settings → Relay shows it with a copy button, and the Webhooks
page shows it in front of `/api/webhooks/` when no public address of your own
(`oauth.publicUrl` or `PUBLIC_URL`) is set. Senders get the address followed
by the usual path, for example `https://relay.octipus.cc/in/<slug>/api/webhooks/github`.
Octipus asks the relay for the address within a minute of the switch being
turned on (it reads the switch once per fetch). Turning the switch off retires
the address; turning it on again gives a new one, so senders need updating.

**What is forwarded.** Only paths under the install's public webhook routes:

| Path | Used by |
|---|---|
| `api/webhooks/<path>` | Webhook hooks (HMAC-signed, GitHub, Gitea, GitLab, …) |
| `api/hooks/incoming/<id>` | Incoming hooks with a bearer secret |
| `api/channels/whatsapp/webhook` | WhatsApp Cloud API |
| `api/channels/teams/webhook` | Microsoft Teams (Bot Framework) |
| `api/voice/webhook/<provider>` | Voice call webhooks |

The path is checked as the sender wrote it, still percent-encoded: only
plain path characters and escapes of printable characters other than `.`,
`/` and `\` pass, and no segment may be empty, `.` or `..`. Anything else
answers `404` before the body is read and is not queued. Octipus checks the
same rules again, and that the address it is about to call still has that
exact path, before it replays a request. The relay forwards the method, the
raw path, the query, the body (byte for byte, so signatures still verify) and
headers, except hop-by-hop headers, `Host`, `Cookie`, `Forwarded`,
`X-Forwarded-*`, `X-Real-IP` and `CF-*`. The sender's address travels with
the request: the TCP peer, or Cloudflare's `CF-Connecting-IP` when the relay
runs with `RELAY_BEHIND_CLOUDFLARE=1`. Your install still checks every
signature (HMAC, Meta, Twilio, Bot Framework tokens) itself, so the relay
cannot forge a call.

`Authorization` is forwarded, because incoming hooks take bearer secrets. Such
secrets, and any other secret a sender puts in headers or the body, are stored
at the relay with the request until your install fetches it, and at most one
hour. Answers from `/in/…` carry `X-Content-Type-Options: nosniff` and
`Content-Security-Policy: sandbox`, so nothing in them runs on the relay's
site.

**How it is answered.** Octipus fetches the request from its queue, replays
it against its own listener (`API_HOST`/`API_PORT`, 8 seconds at most) and
posts the answer back. Up to four webhooks are replayed at a time; other
queue messages keep their order. The sender gets the answer when it arrives
within 10 seconds, which covers the verification requests of Meta and Teams
while the install is online. Otherwise, and when 64 senders are already
waiting at the relay, the sender gets `202 {"queued": true}` and the request
is still handled if the install fetches it within 15 minutes; older requests,
and requests that arrive while `relay.ingress` is off, are dropped without a
replay (the relay deletes them after an hour anyway). Answers drop hop-by-hop
headers and `Set-Cookie`, and an answer over 1 MiB reaches the sender as
`502` without a body.

The replay comes from this machine, marked with a secret that changes on
every start, so Octipus takes the sender's address from it for rate limits
and logs, then removes the mark and that `X-Forwarded-For` before any route,
hook or plugin sees the request. For any other request `X-Forwarded-For` is
trusted only from `security.trustedProxies`, as before.

**Delivered at least once.** A request can be replayed twice, for example
after a crash between handling and acknowledging it. Webhook hooks skip
deliveries they have already seen by the sender's delivery id
(`X-GitHub-Delivery`, `X-Gitea-Delivery`, `X-Gogs-Delivery`, GitLab's event
and webhook UUIDs, `Svix-Id`, `Webhook-Id`, `Idempotency-Key`). WhatsApp,
Teams, voice and incoming hooks without such a header have no such check; a
repeat is rare, but it can run twice.

**Limits.** 256 KiB per request body (`413`) and 1 MiB per answer; 120
requests a minute per sender address, checked before the address is looked
up; 60 requests a minute per install (`limits.ingress_per_min`); at most 500
waiting requests (`limits.ingress_depth`) and 32 MiB of them, separate from
the Telegram queue. Past a limit the sender gets `429`, and senders retry.
One poll answer holds at most 4 MiB of messages. The relay never logs bodies
or headers. If the address is abused (it is the only secret in it), turn
`relay.ingress` off and on again: the old address stops working and the new
one differs, so senders need the new one.

**Not covered.** Live voice media streams (`wss`) do not pass through the
relay, and the media stream address is built from `voice.publicUrl`, so voice
calls keep needing a public address of their own. Browser OAuth callbacks
reach the install on your own network and do not use the relay; OAuth
behaviour does not change with `relay.ingress`.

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

### Web push needs no relay

The installed web app (PWA) gets notifications through the browser's own
Web Push, without the relay and without Firebase. Turn on **Settings →
Notifications → Notify me on this device** in each browser that should
notify. The browser must reach the install over HTTPS (or `localhost`); on
iPhone and iPad, Octipus must first be added to the home screen.

The install posts each push straight to the browser vendor's push service
(Google, Mozilla, Apple or Microsoft; no other address is accepted). The
message is encrypted to the browser (RFC 8291), so the push service sees only
its size and timing, and the full title and text are sent, as with an own
Firebase setup. The install signs requests with a VAPID key (RFC 8292) that it
generates on first use and keeps in the system vault as `web_push_vapid`,
which no agent or route can read. The VAPID contact is `oauth.publicUrl` (or
`PUBLIC_URL`) when it is an https address. Subscriptions the push service
reports as gone or as made with another key are deleted, signing out removes
the browser's subscription, and each user keeps at most ten (the oldest is
dropped).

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
