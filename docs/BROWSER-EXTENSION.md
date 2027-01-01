# Browser Extension

> **v2.0.0**: Extension upgraded from 8 to 24 commands. New capabilities include tab management, advanced interactions (hover, drag, scroll, key press), storage access, console/network monitoring, and dialog handling. New permissions required: `tabs`, `cookies`.

Chrome extension that gives AI agents access to the user's real browser — with existing cookies, sessions, and authentication. It uses the logged-in browser profile; sites can still reject automation or require user interaction.

## Why

The [server browser](INTERNET.md) starts in an isolated Chromium context without your personal cookies. Many sites detect and block automated browsers. The browser extension bridges to the user's real Chromium instance, so agents can:

- Navigate and interact with authenticated pages
- Use existing OAuth sessions (GitHub, Google, etc.)
- Work in the existing browser session; CAPTCHA challenges may still require the user
- Take screenshots of real page state

## Architecture

```
Agent Worker
    │
    ▼
Browser extension tool (rust/crates/octipus-tools/src/browser_ext.rs)
    │
    ▼
Browser bridge (rust/crates/octipus-api/src/gateway/bridge.rs)
    │ WebSocket (ws://localhost:3005/ws/browser-bridge)
    │ (dedicated bridge, separate from /gateway protocol)
    ▼
Chrome Extension (browser-extension/)
    │
    ├─ Service Worker (background.js) — WebSocket client, command dispatch
    ├─ Content Script (content.js) — element highlighting
    └─ Popup (popup.html/js) — settings, connect/disconnect
```

Commands are sent as JSON over WebSocket with a unique ID. The extension executes the command and returns the result (or error) with the same ID for promise resolution.

## Setup

### 1. Install Chromium

```bash
# Manjaro / Arch
sudo pacman -S chromium

# Ubuntu / Debian
sudo apt install chromium-browser

# Fedora
sudo dnf install chromium
```

### 2. Load the Extension

1. Open `chromium://extensions`
2. Enable **Developer mode** (toggle, top right)
3. Click **Load unpacked**
4. Select the `browser-extension/` directory (or `~/.octipus/browser-extension/` if installed via setup wizard)

### 3. Configure

1. Click the extension icon in the toolbar
2. Enter the backend URL: `ws://localhost:3005`
3. Enter a personal access token or session token (see [API authentication](API.md#getting-an-api-token)); the vault `MASTER_KEY` is not accepted for API authentication
4. Click **Connect**

The badge shows **ON** when connected, **OFF** when disconnected.

### Automated Install

Load the extension from the checkout using the manual steps below.

## Pick an element for the chat

Connected, open the extension's popup and choose **Pick an element for the chat**.
The element under the pointer is outlined; click it, or press **Escape** to
cancel. The click does not reach the page.

Your open Octipus chat shows a card with the screenshot and the selector.
**Add to message** puts the address, selector, HTML and main computed styles into
the message box and attaches the screenshot. Nothing is sent until you send it.

- The badge shows ✓ when an Octipus tab got it. Any Octipus page counts, and only
  a chat shows the card.
- The HTML is cut at 12,000 characters. Values of password and hidden fields are
  left out, but other text on the page goes along: look before you send.
- It is refused while saved-Login protection is on.
- Elements inside frames cannot be picked; the frame itself can.
- It needs a personal access token: the legacy master key belongs to no user.

Reload the extension after updating Octipus.

## Available Commands

### Navigation & Tabs

| Command | Description | Permission |
|---------|-------------|------------|
| `navigate` | Navigate active tab to a URL | ASK |
| `new_tab` | Open a new browser tab | ASK |
| `close_tab` | Close a tab by ID | ASK |
| `select_tab` | Switch focus to a tab by ID | ASK |
| `get_tabs` | List all open tabs | ALLOW |

### Screenshots & Content

| Command | Description | Permission |
|---------|-------------|------------|
| `screenshot` | Capture visible tab as base64 PNG | ALLOW |
| `extract_content` | Extract text, links, forms from page | ALLOW |

### Interactions

| Command | Description | Permission |
|---------|-------------|------------|
| `click` | Click element by CSS selector; supports `doubleClick` parameter | ASK |
| `fill` | Fill input field with value | ASK |
| `select` | Select option in a `<select>` element | ASK |
| `hover` | Hover over an element by CSS selector | ASK |
| `press_key` | Press a keyboard key (e.g. Enter, Tab, Escape) | ASK |
| `scroll` | Scroll the page or an element by pixel offset | ASK |
| `drag` | Drag an element from one position to another | ASK |

### Waiting & Debugging

| Command | Description | Permission |
|---------|-------------|------------|
| `wait_for` | Wait for an element or condition to appear | ALLOW |
| `highlight` | Visually highlight an element on the page | ALLOW |

### JavaScript & State

| Command | Description | Permission |
|---------|-------------|------------|
| `evaluate` | Execute JavaScript in page context | ASK (dangerous) |
| `get_cookies` | Get cookies for a domain | ASK (dangerous) |
| `set_cookies` | Set cookies for a domain | ASK (dangerous) |
| `get_storage` | Read localStorage or sessionStorage values | ASK (dangerous) |
| `set_storage` | Write localStorage or sessionStorage values | ASK (dangerous) |

### Monitoring

| Command | Description | Permission |
|---------|-------------|------------|
| `get_console` | Retrieve captured console log entries | ALLOW |
| `get_network` | Retrieve captured network request/response log | ASK |

### Dialogs

| Command | Description | Permission |
|---------|-------------|------------|
| `handle_dialog` | Accept or dismiss a browser dialog (alert, confirm, prompt) | ASK |

## Agent Roles with Browser Extension

The `browser-ext` tool is available to these roles:

| Role | Why |
|------|-----|
| research | Browse authenticated sources |
| qa | Test real browser behavior |
| security | Assess authenticated endpoints |
| ai | Interact with AI platforms |
| general | Fallback access |

## WebSocket Protocol

### Extension → Backend

```json
// Handshake
{ "type": "connect", "version": "2.0.0", "tabCount": 5, "userAgent": "..." }

// Command result
{ "type": "result", "id": "cmd-123", "result": { ... } }

// Error result
{ "type": "result", "id": "cmd-123", "error": "Element not found" }

// Tab change notification
{ "type": "tab_update", "tab": { "id": 1, "url": "...", "title": "..." } }

// An element the user picked
{ "type": "element_picked", "element": { "url": "...", "title": "...", "selector": "...", "html": "...", "styles": "..." }, "screenshot": "data:image/png;base64,..." }
```

### Backend → Extension

```json
// Connected acknowledgment
{ "type": "connected" }

// Command request
{ "type": "command", "id": "cmd-123", "command": "navigate", "params": { "url": "..." } }

// Pong
{ "type": "pong" }

// A picked element was passed on, to this many Octipus tabs
{ "type": "element_sent", "tabs": 1 }
```

## Security

- WebSocket authenticated via personal access token or session token (passed as `token` query parameter)
- `evaluate`, `get_cookies`, `set_cookies`, `get_storage`, `set_storage`, and `get_network` marked as dangerous — require explicit permission approval
- Navigation, tab management, and interaction commands require ASK-level approval
- Screenshots, content extraction, console capture, and element highlighting default to ALLOW
- The tools do not act on Octipus itself, whatever is allowed: not on a tab that
  shows it (also in a frame, or after a redirect), not by opening its address.
  `get_tabs` lists such a tab without its address and title, and `get_cookies`
  leaves out the session cookie. The `visual` tools use the same browser and
  follow the same rule: they open the page in a tab of its own, take the picture
  and close the tab, which needs version 2.3.0. While a chat with Octipus is the active tab, an agent
  names another `tabId` or opens a new tab
- Commands run one after the other. One for a page that does not answer fails
  after a few seconds, at most 25 while the page still loads or shows a dialog.
  `close_tab` and `navigate` still work on such a tab: its own address decides
- The addresses of Octipus are `oauth.publicUrl` or `PUBLIC_URL`,
  `voice.publicUrl`, `api.corsOrigins` where you set it, and the address the
  extension connects to. On the ports it listens on, and those
  `docker-compose.yml` publishes, these hosts count too, and so does every IP
  address and every name that is only known in a home or company network
  (`mybox`, `mybox.local`, `mybox.lan`). A public name on one of these ports is
  another site's unless you configured it: set `PUBLIC_URL` if you open Octipus
  under such a name
- The server checks the address of the tab with every version of the extension.
  Version 2.3.0 (Chrome 106 or newer) checks again in the browser right before it
  acts. Only this version sees Octipus in a frame of another page, notices that
  a tab changed its page between the check and the action, and knows the address
  the extension connects to. Reload the extension after an update
- v2.0.0 requires the `tabs` and `cookies` browser permissions

## Troubleshooting

**Extension won't connect:**
- Check that the backend is running (`octipus status`)
- Verify the API key is a valid personal access token (from Settings → API Tokens) or session token; do not use `MASTER_KEY`
- Check the service worker console in `chromium://extensions` for errors

**Commands time out:**
- Default timeout is 30 seconds
- Check that the target tab is loaded and responsive
- Try with a specific `tabId` if multiple tabs are open

**Badge shows "!":**
- Connection error or authentication failure
- Click the extension icon to see status details

**Last updated 2026-12-29.** Checked against the Rust source. Examples were reviewed in code without running a live instance.
