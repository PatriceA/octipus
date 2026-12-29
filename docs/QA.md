# Release checklist

What only a person and real services can show, in about an hour. Everything else has a
test ([Testing](TESTING.md)). Use a copy of your data for steps 1 to 3, never the install
you work with.

Go through it before a release. If a step fails, open an issue with the step, what you
saw and the server's log (`octi logs`, or `docker compose --env-file .env.compose logs
octipus`). "Report a problem" in the menu of your account adds the version.

## 1. Fresh install (15 minutes)

- [ ] With Docker, as in [Docker](DOCKER.md). Open the printed address, sign in and
      finish the setup. A first chat gets an answer.
- [ ] On Windows, in WSL2, with the [one-command installer](INSTALLATION.md#one-command-installer).
      The browser on Windows opens the page, also after a restart of Windows and
      `octi start`.

## 2. Upgrade and backup (15 minutes)

- [ ] Copy your install: `octipus backup`, then restore it on another machine with the
      same master key ([Backups](BACKUP.md)).
- [ ] Update that copy to the new version and start it. The log shows no error.
- [ ] Your chats, notes, files, to-dos, schedules, plugins and models are there. An old
      chat goes on. A secret of the vault still works.
- [ ] Back up the updated copy, and restore that one on the first machine.

## 3. Real models (10 minutes)

- [ ] One of each kind answers: an API, a CLI agent, a local one.
- [ ] The API model uses a tool, and asks you before it runs a command.
- [ ] Stop a long answer. It ends within a few seconds, and the next message works.
- [ ] The cost page shows about what the provider's own page shows.

## 4. Mail, calendar and a chat channel (10 minutes)

- [ ] New mail arrives. Let an agent draft an answer, change it and send it. It arrives
      once.
- [ ] An event made in Octipus is in your calendar app, and the other way round.
- [ ] A message in Telegram, Slack or another [channel](CHANNELS.md) gets its answer
      there. A schedule posts there at its time.

## 5. Desktop app and phone (5 minutes)

- [ ] The [desktop app](DESKTOP.md) connects, shows a chat and notifies you when it is
      closed to the tray.
- [ ] On a phone, over your own address: sign in, chat, attach a photo, read a note.
      Turn the phone and lock it once. The chat is still live.

## 6. The plugin store (5 minutes)

- [ ] Admin → Plugins shows the store's plugins as signed. Install one with Docker and
      use it in a chat.
- [ ] The store's `keys.json` is valid for at least one more month. Otherwise renew it
      with the root key, as the
      [store's repository](https://github.com/PatriceA/octipus-plugins) describes, before
      the release.

## Then

Use this version yourself every day for two weeks. It is ready when that brings no data
loss and nothing that stops you.

**Last updated 2026-12-28.** Replaces the manual scenarios of 2026, which are in the Git
history.
