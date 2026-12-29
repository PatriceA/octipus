# Getting started and setup

`octi setup` installs Octipus: storage, secrets, the admin account, one model
and a few optional tools. Open `/setup` to check the host's setup status.
A confirmed incomplete setup directs the operator to `octi setup`. An
unavailable status gives you a way to retry the check.

## Getting started as a member

Open **Getting started** from the Desktop or the launcher (`/onboarding`).
When chat needs attention the Desktop link can say **Get help starting a chat**.
If your account or personal workspace has a chat model assigned, choose a first task, such as
**Plan my week**, or **Ask something else**. Choosing a task fills in a draft.
Review or edit the request before you send it. Model assignment is checked
when the guide opens. If the workspace's model is unavailable, you can
change it in **Workspace setup**. The first message uses the model
selected for the conversation.

If chat needs a model, follow the instructions for your account. For shared
models, ask your Octipus administrator for access. If your account uses
its own models, open **My models** to add a personal model with your
provider credentials and assign it to the everyday lane. Once you have access,
use **Recheck chat access**. The personal setup links take you to account
connections, workspace setup and any enabled mail or channel settings.
Open **Personal setup guide** to review optional connections, workspaces
and agents for your account.
Use the Desktop's workspace switcher to create or switch workspaces.

Choose **Try a sample task in finance, office work or another area** to
see an example and check the expected answer even before you have chat
access. [Practice a monthly report](DAILY-WORK.md) walks through the files,
draft and review.

## Setup guide for administrators

After installation, sign in at `http://localhost:3007` with the account you
created in the terminal. Open **Setup guide** from the Desktop. Choose
**Start with the basics** or pick areas to configure and review the plan
before applying changes. The guide is always available at `/onboarding`.

**Start with the basics** focuses on the AI model and offers a
[first task](#what-it-asks) when chat has a model assigned.
Choose **Keep the current assignments** to check a supported shared model
connection and preserve the topic assignments.

You do not need a mailbox, an embedding model, a project folder, a second AI
model, background agents or Companion supervision to start chatting. Those
can be added later in Settings or by running `/onboarding` again. API usage
is billed by the provider; a consumer chat subscription alone is not an API
key. A coding CLI instead needs its own installation and sign-in on the
machine running Octipus; see
[Subscription logins and provider terms](CLI-AGENTS.md#subscription-logins-and-provider-terms).

The dedicated guide is centered in the workspace and uses the same surfaces,
typography and Companion accent as the rest of the app, including dark mode.

## What it asks

**1. Basics or a tailored setup.** Start with the basics, or pick one or more:

| Use case | What it sets up |
|---|---|
| **Build software** | Coding CLIs as models (Claude Code, Codex, Gemini CLI), the folder with your repositories, a GitHub token, your issue tracker, a coding agent for your tasks |
| **Run my company** | Your mailbox, the inbox watch, standing instructions, permissions for background agents, an agent for your ideas |
| **Product management** | Your issue tracker, a product agent (role `pm`), calendar check-ins |
| **Research and knowledge** | Document search (an embedding model), a research agent |

**2. A few questions, one section at a time.** Four sections appear for
every tailored setup. The others come with a use case:

| Section | For | Questions |
|---|---|---|
| AI models | All use cases | API key, a coding CLI or Ollama; a second model that checks work; document search (on this server, Ollama or OpenAI; optional) |
| Areas of work | All use cases | separate areas (personal workspaces), a shared space for a team, one login per company with its own mailbox |
| Your chat | All use cases | Telegram (bot token and link code), Slack, Discord, Mattermost, Teams or WhatsApp |
| Images & audio | All use cases | generate images (OpenAI or Gemini, bound to the Image generation lane); voice on this server (faster-whisper and Kokoro) or in the cloud (OpenAI or Mistral), bound to the Transcription and Speech lanes. Both start at "no": nothing is bound unless chosen. A provider without a stored key asks for one, or leaves a to-do |
| Building software | Build software | coding CLIs, coding lane, repositories folder, GitHub token, coding agent and how it works tasks |
| Issue tracker | Build software, Product management | GitHub Issues (through the GitHub tool, nothing to connect), or, for admins, another tool by its MCP address |
| Your company | Run my company | name and what it does, inbox watch, what is urgent, draft or send replies, check interval, idea agent |
| Product work | Product management | product agent, calendar check-ins |
| Mailbox and calendar | Run my company, Product management | Google or Microsoft |
| Research | Research and knowledge | research agent |

When a question can use an existing setting, it starts from the current
value. A check beside a section means you advanced after reviewing it.
Jumping ahead in the row leaves other sections unmarked. The guide focuses
the new section heading when you move between steps. Use the arrow keys
to change a radio choice. If an answer needs attention, the guide focuses
the error next to the question.

**3. Review.** A numbered list of everything the guide will do; steps that
need you are marked "needs you". Below it, **Already set up, left as it is**
lists what the guide found in place and will not touch, such as a connected
mailbox, a linked chat, an agent that is already on, or a permission that is
already Allow. Setup done by hand before the guide counts.

**Needs action** lists blocked steps, the reason and who can resolve them.
For example, an administrator must enable an install-wide module. The guide
links to the relevant setting when you can make the change. A step that
depends on a blocked step waits for the prerequisite before it can run.

A step that depends on something already in place runs straight away. For
example, the inbox watch needs a connected mailbox, and an already connected
mailbox counts.

**4. Set it up.** The steps run one at a time:
- A model must pass its connection check before it is assigned to the five
  text lanes. The guide sends a short test message through the selected API,
  local model or coding CLI. Provider usage charges may apply.
- The guide reuses an enabled Ollama model only when its saved model ID and
  server address match. Resolve a name conflict in **Models**, then retry.
- The guide checks a saved model's provider and model ID before reusing its
  name. A custom endpoint or credential override that the guide cannot probe
  stays untested when you keep that connection.
- Partial setting-write errors count as failures even when the HTTP request
  returned 200. The guide reads server state again to confirm chat and model
  assignments, requested modules, and background permissions when selected.
  Failed, skipped and blocked steps cannot count as completed steps.
- Save errors stay visible. A failed refresh does not retry against an old
  snapshot.
- A failed step stops only the steps that depend on it.
- A popup sign-in or chat link code waits for you. You can skip it.
  For work on another page, follow the link and use **Finish the rest** to
  rebuild the plan from a fresh read.
- The results report assignments separately from tests. For example, an
  everyday model gives chat an assignment even when other text lanes are
  empty. Document search requires its own self-check when selected. The
  background status shows the model and server heartbeat prerequisites.

**5. Your first task.** Below that list are up to four requests that this
installation can do now. Each opens a chat with the text filled in; you can
change it, and nothing runs until you send it.

| Request | Offered when |
|---|---|
| Brief me on today | your mailbox is connected and the inbox module is enabled |
| Explain one of my projects | a workspace folder is set (admins) |
| Fix one open issue | a workspace folder is set and you picked **Build software** |
| Research a question | you picked **Research and knowledge** |
| Turn an idea into a spec | you picked **Product management** |
| Plan my week, See what you can do here | a chat model is assigned and the guide has no failed or skipped chat connection check |

Run the guide again at any time: what is already in place is listed as done
and left alone. **Finish the rest** plans again from the same answers and the
current server state. Previously created logins are retained during a retry.

## How it works

- **Questions and plan** live in `src/shared/onboarding/`:
  - `use-cases.ts` holds the use cases, sections and questions;
  - `plan.ts` holds `buildPlan`, a pure function from answers and the current
    state to steps;
  - `first-tasks.ts` holds the requests offered at the end.

  The web guide and the tests use the same code.
- **The steps** run through the ordinary API routes, with your own session.
  Every check those routes make still applies: admin-only settings,
  workspace-root limits, known roles, permission levels. A step whose result
  already exists becomes a `done` step: it is listed, and nothing is called.
- **The first step switches on modules** ([MODULES.md](MODULES.md)). The use
  cases picked bring their modules:
  - `company`: cases, contacts and records; mail; scan folders; protection
    levels; the email inbox; people and profiles.
  - `product`: live artifacts, people and profiles.
  - `research`: recall and live artifacts; its research agent is the
    `research` role's agent, set up in the guide's Research section. Reader and Research are
    the example plugins ([PLUGIN-PACKAGES.md](PLUGIN-PACKAGES.md#bundled-plugins)),
    not product features, so the guide does not offer them.
  - `development`: none, so a developer gets the core only.
  - A chat picked to talk to Octipus from (Telegram, Slack, …) turns on the
    chat channels. Voice no use case brings: choosing voice under Images &
    audio turns it on (local engines are installed through `POST /api/voice/engines/install`,
    cloud ones bound through `POST /api/voice/engines/use`),
    or tick it in the picker below, or turn it on in Settings → Modules. Only an admin's run has this step.
  It only turns modules on, never off, so running the guide again with fewer
  use cases changes nothing that is on. It calls `POST /api/modules/enable`.
  A module that cannot be turned on yet (Protection levels without a local
  model) is left off, and the step says why.
- **The plan review has a module picker** (admins). The modules the use cases
  bring are ticked; any other can be ticked too (contacts and records for a
  one-person business that builds software), and a ticked one unticked. One
  already on is shown ticked and cannot be unticked here, nor one the answers
  need (the chat channels for a chat picked to talk from, the email inbox for
  the inbox watch). The choice is the
  `modules.picked` answer; picking other use cases starts it again.
- **`GET /api/onboarding`** reports what is already set up
  (`rust/crates/octipus-api/src/routes/onboarding_state.rs`). Install-wide facts (model rows, provider
  key availability, MCP servers, CLI tools on the host) are shown to admins.
  The caller's chat assignment follows ordinary personal chat routing. A
  failure reading model assignments surfaces as an error so the guide cannot
  finish against an unavailable model registry.
- **`GET /api/onboarding/progress`** returns only the saved progress. The home
  page reads it first for administrators, and reads the full state only when
  their guide is shown. Members use the state read to see whether chat has a
  model. Opening **Getting started** saves no setup progress. The optional
  personal setup guide saves your choices when you use it.
- **`PUT /api/onboarding/progress`** saves your choices in
  `users.preferences.onboarding`, minus every secret. Secrets go straight to
  the call that stores them (settings, vault) and are cleared from the page
  once the run ends.
  An incomplete run clears the previous completion marker so the guide can
  appear on the home page again.
- **`PUT /api/onboarding/standing-instructions`** writes the heartbeat's
  standing-instructions note at user level and pins it. If you already have
  one, the guide appends to it under a dated heading.

## Separate companies

Octipus connects one Google and one Microsoft mailbox per login. Companies
that each have their own mailbox each need their own login. When an admin
picks **Run my company** and separate areas, the guide offers to create those
logins:
- each gets a random password, shown once at the end;
- sign in as each login to connect that company's mailbox and run the guide
  for it.

Areas of work (personal workspaces) keep chats, tasks, notes and documents
apart, but they share your mailbox and chat.

## Setup journey and readiness boundaries

The Linux, macOS, and WSL2 installer builds the Rust backend and MCP binaries, then runs `octipus setup --non-interactive`. Complete model checks and optional configuration in the web guide. On Windows, install through WSL2 or Docker.

| Stage | What it does | What that proves |
| --- | --- | --- |
| Installer | Checks Git, curl, and Cargo, then builds the Rust binaries | The application can start on that machine; it does not install every optional program |
| Terminal setup | Chooses storage, creates/reuses secrets, starts a temporary backend, registers/logs in the admin | A reachable backend and an administrator account |
| Model setup | Stores the provider key in the vault, registers a model and assigns the text lanes | Configuration exists; the terminal wizard does not itself run a model completion |
| Basic web guide | Reads existing setup, collects any missing model details, runs the model check, then binds a newly chosen model | An API/local model responds, or the selected CLI executable is present; tool use and CLI sign-in still need a real chat |
| Tailored web guide | Reviews and applies optional modules, areas, tools, accounts and background settings | Only steps whose receipts succeeded; skipped sign-ins and failed steps stay outstanding |
| First chat | User sends a request through the real agent | The chosen model and chat execution work together |

The guide preserves existing model assignments when you choose **Keep the
current assignments**. For supervision, open **Goals & reports**. You can
review checks in **Periodic checks** and configure execution access in
**Environments**. Document search is off until someone chooses and
configures an embedding model.

Host and provider requirements:

- The installer still requires Git (2.31 or newer), curl, and a Rust toolchain.
  Missing prerequisites produce instructions, not automatic installation.
- API providers require an account, credentials and any required billing.
  Local Ollama models need an Ollama server and the downloaded model.
- Model checks prove connectivity, not tool-calling quality or successful
  completion of arbitrary work. Custom providers without standard connection
  details and non-admin users need their administrator to verify the model.
- Mail OAuth clients, remote services, phone/USB access and installed-program
  credentials require their own configuration. Optional setup can be deferred;
  it should not be mistaken for a finished integration.
- Companion supervision is a separate optional configuration and model
  binding. A working ordinary chat does not imply supervision is enabled.

**Last updated 2026-12-29.** Checked the member and admin flows in Chromium
with stubbed API responses.

## Practice before connecting real data

Open **Getting started** and choose **Try a sample task**. The examples at
`/onboarding?view=examples` use fictional data. Choose Finance, Office work,
Customer service, HR, Projects, Research or Development. Check the expected
answer directly on the page even if no model is connected.

In a writable personal workspace with a chat model, open a sample draft.
Choose **Normal** if asked, read the whole draft, edit it and send it when
ready. Opening a draft does not send the request. Sending uses the configured
model and may incur costs.

For a monthly report, download both practice CSVs, open the monthly draft
and attach them in chat. Ask for actual minus budget in EUR. Check Marketing
(+2,000), Travel (−500) and the total (+1,500) against the source rows.
The reusable draft asks for a review before export. It does not configure a
schedule. Find previous conversations under **Browse sessions** on the desktop.
