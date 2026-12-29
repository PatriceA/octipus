# Desktop App (Tauri)

Octipus ships a native desktop client built on [Tauri v2](https://tauri.app). It connects to a separate Octipus backend running locally, on your LAN or in a remote deployment. The tray can start a local backend through `octi`. On first launch (or when the saved backend is
unreachable) the app shows a connection screen where you enter the backend URL
and log in.

> Related: [CONFIGURATION.md](./CONFIGURATION.md) (backend setup),
> [DOCKER.md](./DOCKER.md) (running the backend in Docker).

---

## TL;DR

| Question | Answer |
|---|---|
| What is it? | A native desktop window wrapping the Octipus web UI (Vite static build) |
| Backend | Connects to a separate `octipus` process |
| How to launch | `octi desktop` (dev) · `octi desktop --build` (distributable bundle) |
| Install deps (once) | `scripts/install-desktop-deps.sh` or `install.sh --desktop` |
| Required extras | Rust toolchain + Tauri v2 system libs (webkit2gtk-4.1 on Linux) |
| Tauri config | `web/src-tauri/tauri.conf.json` |
| Web dev port | `3008` (separate from the regular web UI on `3007`) |
| Background use | Closing the window keeps the companion in the tray, notifying |
| On screen | An opt-in [desk pet](#desk-pet), a small window on top of the others |

---

## Prerequisites

### 1. Client build dependencies

Use Node 24.24.0 to install the client dependencies from the repository root.
The Rust backend runs separately.

```bash
npm ci
npm --prefix web ci
```

The Tauri CLI is installed with the `web/` dependencies — no separate `cargo
install tauri-cli` needed.

### 2. Desktop-only deps (Rust + system libs)

The desktop app needs:

- The **Rust toolchain** (`cargo`) — installed automatically by the script via
  `rustup` if not present.
- **Tauri v2 system libraries** — platform-specific:

| Platform | Key package |
|---|---|
| Arch / Manjaro | `webkit2gtk-4.1` |
| Debian / Ubuntu | `libwebkit2gtk-4.1-dev` |
| Fedora | `webkit2gtk4.1-devel` |
| openSUSE | `webkit2gtk-4_1-devel` |
| macOS | Xcode Command Line Tools |

Install everything in one shot:

```bash
# From the repo root
scripts/install-desktop-deps.sh

# Or skip system-lib installation (CI/containers where you manage them yourself)
scripts/install-desktop-deps.sh --no-sudo
```

The script is **idempotent** — re-running it is a no-op when all deps are
already present. It also warms the Cargo cache (`cargo fetch`) so the first
build doesn't stall on a slow network.

You can also fold this into the one-shot installer:

```bash
curl -fsSL https://raw.githubusercontent.com/PatriceA/octipus/main/scripts/install.sh | bash -s -- --desktop
```

---

## Launching

### Development mode

```bash
octi desktop
```

This runs `npm run tauri:dev` in `web/`, which:
1. Starts the Vite dev server on port `3008`.
2. Opens the Tauri window pointed at that dev server.

Changes to the web frontend hot-reload in the window. The backend must already
be running elsewhere (`octi start` or a remote URL — the app prompts you for it
on first launch).

A release build of the server does not accept the dev server's origin
(`http://localhost:3008`); only a debug build does. Against a release server,
add it to `CORS_ORIGINS` while you develop.

### Build a distributable bundle

```bash
octi desktop --build
```

Produces a platform-specific installer/binary under
`web/src-tauri/target/release/bundle/`. This is equivalent to
`npm run tauri:build` in `web/`.

---

## Connecting to a backend

The Tauri desktop app connects to a running Octipus backend. A Windows desktop client can connect to a backend in WSL2, Docker or on another host. On first launch (or when it cannot reach
the previously saved backend) it shows a connection screen. Enter the backend
URL, e.g.:

| Scenario | URL |
|---|---|
| Local `octi start` | `http://localhost:3005` |
| Another machine on the LAN | `http://192.168.1.x:3005` |
| Remote / cloud deployment | `https://your.octipus.example.com` |

Authentication uses a **bearer token** returned by the mobile-login endpoint
and attached as `Authorization: Bearer` for cross-origin requests. Log in with your
normal Octipus credentials.

If you are running a local backend for the first time:

```bash
octi start          # bring up the backend
octi desktop        # open the desktop client
```

`octi desktop` will detect no running backend on the default port and remind you
to start one (or point at a remote URL from the connection screen).

---

## The companion in the tray

The desktop app keeps your companion in the system tray — the notification
area on Windows, the menu bar on macOS, the app-indicator area on Linux — drawn
in the shape and colour you chose on the Persona page and animated by what it
is doing across all of your conversations:

| Icon | Meaning |
|---|---|
| Fidgeting arms | Working on a turn (the tooltip says how many conversations) |
| Yellow `!` badge | A permission request or approval is waiting for you |
| A jump and a sparkle | A turn just finished |
| Slumped and grey | A turn failed, or the connection to the server was lost |
| Eyes closed, `z` | Nothing has happened for twenty minutes |

**Menu.** The first line repeats the status. Below it: *Open Octipus*;
*Waiting for you* (below); the
server line (*running on port 3005*, *not running*, or for a remote backend
*connected* / *not reachable*), checked every ten seconds; *Start local
server*, enabled when the configured backend is on this machine and down — it
runs `octi start` (found next to the app, in `~/.octipus/app`, `OCTIPUS_HOME`
or `PATH`, through a login shell on macOS/Linux);
*Notifications*; *Start at login*; *Keep running when the window closes*;
*Quick ask* and *Desk pet* (below); and *Quit Octipus* (the server keeps running — stop it with `octi stop`).

**Waiting for you.** Permission requests, approvals and questions are listed
here, then the other threads that [need you](API.md#needs-you) in any of your
workspaces, such as a failed run or a goal's decision (eight entries, the rest
counted). Each opens to what is asked, with *Approve*, *Deny* and *Open*.
*Approve* is there only when the entry shows the whole request: at most three
lines of 80 characters, with no hidden characters. A question, a choice, a key,
a recovery check or a thread without a request is answered in the app. An answer the
server refuses, for a request already answered elsewhere, comes back as a
notification. The list was tried on Linux under a virtual X display, not yet
on a real desktop, Windows or macOS.

**Away.** While the screen is locked, another user has it, or there has been no
keyboard or mouse input for 5 minutes, the app holds its notifications, those
for the conversation left open on screen too. When you
are back, a single one arrives as it was; several become one summary, and the
[daily brief](WORKSPACE_DESK.md) on the home page covers the absence. A question
answered meanwhile (from your phone, say) is not repeated. Switch this off with
*Hold them while I’m away* under *Presence & notifications*, which also says
what your computer can tell. Held notifications are lost if the app quits.

| System | No input | Locked |
|---|---|---|
| Windows | the session's last input | the session's lock state |
| macOS | the login session's last input | the login window (no permission needed) |
| Linux, GNOME | GNOME's idle monitor | logind and the screen saver |
| Linux, other Wayland (KDE, Sway, Hyprland) | the `ext-idle-notify` protocol | logind and the screen saver |
| Linux, X11 | the X screen saver extension | logind and the screen saver |

Only input counts: watching a video without touching anything is away. There are
two exceptions, both counting as present: a Wayland compositor with only the
first version of the protocol (Sway 1.9, say) while a video keeps the screen
awake, and an X11 desktop where a player resets the screen saver to do the same.
The screen savers asked are those of GNOME, KDE (the freedesktop one),
Cinnamon, MATE and Xfce. What a system cannot say counts as present, so nothing
is held on a guess. A screen locker that reports to neither logind nor a screen
saver (swaylock on its own) is not seen; the 5 minutes without input still are. The Linux rows were
tried against a virtual X display, a headless Sway and stand-ins for the GNOME
and logind services, not on a real desktop. The Windows and macOS code is built
and asked once by CI, and was not tried with a person leaving the computer.

**Clicks.** On Windows a left click opens the window and a right click the
menu. On macOS a click opens the menu, and the Dock icon reopens a hidden
window. Linux panels open the menu on click (app indicators report no clicks
to the app); use *Open Octipus*.

**Background.** With *Keep running when the window closes* on (the default),
closing the window hides it; the app stays connected and keeps notifying. With
*Start at login* on, the app starts hidden in the tray. Launching it again
brings the running app forward instead of opening a second copy.

**Notifications.** Native notifications say when work is done, a question or
approval needs you, or a turn failed. Which of these you get, a soft chime,
and "only when that conversation isn't on screen" are set on the Persona page
under *Presence & notifications* (per computer); the tray's *Notifications*
switch mutes them all. Desktop notifications do not open the conversation when
clicked — use the tray or the window. The browser web UI has the same moments
as browser notifications (opt-in, it asks for permission, and a click opens
the conversation) plus an animated tab icon.

How it fits together: the webview follows every conversation over the gateway
(`src/shared/companion-presence.ts`), draws the icon frames from the saved
appearance (`src/shared/companion-frames.ts`) and hands them to
`companion_update`; a thread in `web/src-tauri/src/companion.rs` flips through
them, so the icon keeps moving while the window is hidden. Another thread in
`web/src-tauri/src/away.rs` looks every five seconds whether you are away and
tells the webview when that changes (`web/lib/away.ts`).

---

## Quick ask

**Alt+Shift+Space** (Option+Shift+Space on a Mac) opens a small panel at the
bottom of the display your pointer is on, over whatever you are doing.

- **Hold** the keys and talk; release to send. This needs speech recognition on
  the server (**Settings → Voice**).
- **Tap** them to type instead. The panel also asks for typing when the server
  cannot hear or the microphone cannot be opened.
- **Drop files** on the panel, up to 10 of 10 MB each, and ask about them. They
  go with the next message, typed or spoken. While
  [protection levels](PROTECTION-LEVELS.md) are on, it asks first how sensitive
  they are. The panel takes no files while it listens or waits for a reply.
  Closing it lets go of files not sent yet.

What you ask goes into your companion conversation, so it needs a companion in
your personal workspace. The panel shows the reply as plain text and hides it
after 12 seconds unless the pointer is on it. Click the reply to open the
conversation. It says *Still working* after two minutes. The × closes it, and Escape does while
you are typing. Untick *Quick ask* in the tray menu to give the shortcut back.

When something is waiting, the panel shows the oldest one with *Approve*,
*Deny*, *Open* and *Later* (which only puts it aside here). While your own
question runs, only its request is shown; a half-typed question is not
replaced. *Approve* appears only when all of the request fits on screen.

Limits:

- The shortcut is fixed. When another program holds it, the menu entry stays
  unticked; ticking it says why.
- If the companion is busy, the message waits for the current turn.
- Replies are shown, not spoken. The main window's notifications still arrive.
- **Linux:** global shortcuts need X11, so there is none on Wayland. The
  app's webview does not offer the microphone as far as we know: type instead.
- The native side was run on Linux under a virtual X display. Windows and macOS
  are compiled and tested in CI, but the panel has not been tried there.

---

## Desk pet

Your companion in a small window of its own, on top of your other windows. It
is off until you tick *Desk pet* in the tray menu, or *Desk pet: keep … on
screen* on the Persona page under *Presence & notifications*; unticking either
closes the window. The switch and the pet's place belong to this computer.

- A **badge** shows how much waits for you: the same list as the tray's
  *Waiting for you*. **Click** the pet to open the first of them, or Octipus when
  nothing waits. Nothing is approved from the pet itself.
- **Drag** it where you want it. It comes back there after a restart.
- When the companion dozes, after twenty quiet minutes, the pet moves to the
  nearest **corner** of its display and sleeps. Something waiting wakes it, and
  it returns to its place.
- While an app is **full-screen** on the pet's display there is no pet window at
  all, also while you work on another display; it returns afterwards. A dialog
  or other small window over the full-screen app does not bring it back, a
  window about half the display or larger does.
- It takes no keyboard focus. The window is 96×96 (logical pixels): clicks
  inside that square are the pet's, clicks around it go to what is there.
- While you are away (see above) it holds still.

It draws what the main window knows, so it needs no sign-in or connection of its
own. Closing the main window hides that window as usual and the pet stays; with
*Keep running when the window closes* unticked, the pet closes with the app.

| System | What differs |
|---|---|
| Linux, X11 | See-through where a compositor runs; without one it is a small square card. Dragging needs a window manager. Window managers with a workspace per display are known by name (i3, bspwm, awesome, qtile, xmonad, herbstluftwm); under another of that kind, a full-screen app on a display without the focus may be missed. |
| Linux, Wayland | No program may put its own window on top or at a chosen place: the pet may sit under other windows, does not go to a corner and may not return to where you left it. Of full-screen apps only an X11 one with the focus (XWayland, many games) is seen. |
| Windows | Full-screen means an app's window covers the whole display, taskbar included, and is not a maximized window. The shell's own screens (Start, Alt+Tab, Task View) and overlays do not count. The pet is not in Alt+Tab. |
| macOS | A small square card: a see-through window needs a private API the app does not use. Full-screen is read from the window list, which needs no permission. With the menu bar and the Dock both set to hide, a zoomed window looks the same and hides the pet too. |

The Android app has no desk pet.

Tried on Linux under a virtual X display (Openbox, with and without a
compositor). The Windows and macOS code has been compiled but never run, and
the pet has not been tried on a Wayland desktop or with two displays.

---

## Links

An `octipus://new?prompt=…` link, from a web page or a note, opens the app on a
new chat with that text in the message field. Nothing is sent; see
[links](CHAT-COMMANDS.md) for the other values. The installers register the
address. An AppImage has no installer and registers it each time it starts.

## Architecture

```
Tauri shell (web/src-tauri/)
    │
    ▼
Vite static build (web/out/)       — served by the dev server (port 3008 in dev)
    │
    ▼  HTTPS / HTTP  (bearer token auth)
Octipus backend (port 3005 by default)
```

The Tauri app itself only provides the native window, OS integration (tray,
notifications, start at login), and the application bundle. All AI logic stays
in the backend.

The app commands — `get_backend_url` and `set_backend_url`, and the
companion's `companion_update` (tray frames and status), `companion_notify`
(a native notification, honouring the tray's mute switch) and `companion_away`
(whether you are away) — are declared in an
app manifest (`web/src-tauri/build.rs`) and granted to the main window in
`capabilities/default.json`; a command no capability grants is refused, and
content from a remote origin cannot call them. The quick-ask and desk pet
windows have their own, smaller lists (`capabilities/quick-ask.json`,
`capabilities/desk-pet.json`): the pet may hear how to look, ask for it, open
the app and drag its window, and nothing else. The webview gets no permission
on the notification plugin itself. The webview has no permission on
the settings store itself, so the backend URL changes only through
`set_backend_url`, which accepts `http(s)` URLs only. A new command needs both
its line in `build.rs` and its `allow-<command>` permission.

---

## Troubleshooting

| Symptom | Likely cause | Fix |
|---|---|---|
| `octi desktop` says `cargo not found` | Rust toolchain missing | Run `scripts/install-desktop-deps.sh` |
| Build fails: `webkit2gtk` not found | Tauri system libs missing | Run `scripts/install-desktop-deps.sh` (with sudo, the default) |
| Window opens but shows a blank page | Vite dev server not ready yet | Wait a few seconds; the dev server starts before the window opens but can be slow on first run |
| Connection screen loops / can't log in | CORS misconfiguration, or the backend is not running | Confirm `octi start` is up; check `http://localhost:3005/api/health/ready` |
| App connects but requests fail | Bearer-token mismatch | Log out and log in again from the connection screen to refresh the token |
| `tauri:dev` crashes with Chromium/WebKit errors | WebKit/webkit2gtk version mismatch | Re-run `scripts/install-desktop-deps.sh` to upgrade system libs |
| No tray icon on Linux | The app-indicator library is missing, or GNOME has no indicator support | Install `libayatana-appindicator3-1` (the deps script does); on GNOME enable the *AppIndicator and KStatusNotifierItem Support* extension |
| No notifications | System Focus / Do Not Disturb, the app's notifications turned off in system settings, or *Notifications* unchecked in the tray menu | Use *Send a test notification* on the Persona page to check; on macOS allow Octipus under System Settings → Notifications |
| Notifications show "PowerShell" or a terminal as the sender | A dev build (`octi desktop`) is not an installed app | Expected in dev; a bundle from `octi desktop --build`, once installed, notifies as Octipus |
| *Start local server* does nothing | `octi` not found, or `octi start` failed | The app notifies the reason; run `octi start` in a terminal to see the full output |
| Closing the window doesn't quit | *Keep running when the window closes* is on | Quit from the tray menu, or uncheck that item |
| Slow first build | Cargo compiling from scratch | Expected — subsequent builds are incremental. `scripts/install-desktop-deps.sh` pre-fetches crates to reduce the wait |

---

## See also

- `web/src-tauri/tauri.conf.json` — Tauri configuration (window size, CSP, bundle targets)
- `web/src-tauri/` — Rust source for the shell
- `scripts/install-desktop-deps.sh` — dependency installer
- `bin/octi` (`cmd_desktop`) — the `octi desktop` command implementation

**Last updated 2026-12-21.** Checked launch commands and the client configuration. No desktop bundle was built.
