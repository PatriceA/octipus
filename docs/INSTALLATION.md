# Install Octipus

## Before you start

- Git and the Rust toolchain (`cargo`, from [rustup.rs](https://rustup.rs)). The backend is the Rust `octipus` binary; installing, running and updating it needs no Node.js.
- Linux, macOS or WSL2: Bash and curl, plus a C/C++ toolchain to compile the backend. On Windows, Octipus runs inside WSL2 or Docker; the backend does not run natively on Windows.
- A model: an API key for a hosted provider, or a running Ollama with a downloaded model. Embedded storage (the default) runs a bundled PostgreSQL with pgvector inside the data directory; it needs no Docker, PostgreSQL, Redis or Valkey. The bundle is downloaded once, when the backend is compiled.
- Vendor CLI subscriptions are another option: install and authenticate the vendor CLI separately, then add its CLI model in Models.

## One-command installer

Linux, macOS, or WSL:

```bash
curl -fsSL https://raw.githubusercontent.com/PatriceA/octipus/main/scripts/install.sh | bash -s -- --quick
```

Windows: install WSL2 (`wsl --install`), open its Linux shell and run the command above; the web app opens in the Windows browser. Alternatively use Docker (see Docker below). `scripts/install.ps1` only prints these instructions.

`--quick` uses embedded storage with the default data directory, host and port, asks only for the administrator's username and password, and finishes by starting the backend. Embedded storage needs the bundled PostgreSQL, which is built for Linux x86_64 only; on other platforms (macOS, ARM Linux) the installer stops before building and asks for `OCTIPUS_SETUP_STORAGE=external` with `OCTIPUS_SETUP_DATABASE_URL`, or use Docker. Existing Node installations are upgraded as described in [Upgrading from the Node backend](#upgrading-from-the-node-backend).

The installer clones `main` into `~/.octipus/app`, or fast-forwards an existing clone, and compiles `octipus` and `octipus-mcp` with `cargo build --release --locked`. The first build takes several minutes. It copies both binaries and the `octi` launcher into `~/.local/bin`, installs the prebuilt web app when `OCTIPUS_WEB_DIST` names one, and runs `octipus setup --non-interactive`. Setup writes `.env` (secrets, storage, host and port), applies the database migrations and system seeds, starts the backend temporarily, creates the administrator and the provider settings, and stops it again. This is a source installation of the current development branch, not a pinned release binary.

The backend serves the web app on its own port from `web/dist`. `OCTIPUS_WEB_DIST` is a built web app as a directory or a `.tar.gz` path or URL; its files may sit at the top level or in one `dist/` directory. Without it, and without an existing `web/dist` in the checkout, the backend serves the API only.

```bash
octi start           # migrations are already applied; starts the backend
# Open http://localhost:3005 and log in with the setup account.
octi doctor
octi status
octi logs
octi stop
```

Flags: `--quick`; `--start` starts the backend after setup; `--skip-setup` builds and installs only (on an existing `.env` it applies migrations and seeds); `--non-interactive` never prompts and reads the `OCTIPUS_SETUP_*` variables (see Headless setup); `--desktop` also installs the desktop client's Tauri system libraries. Pass flags after `bash -s --`. Without `--non-interactive`, the installer asks for the administrator account on the terminal unless `OCTIPUS_SETUP_ADMIN_USER` and `OCTIPUS_SETUP_ADMIN_PASS` are set.

The clients are separate and optional. The web app needs only a browser. The terminal clients (`octi tui`, `octi edit`) and the desktop client run on Node.js as clients and are not installed by the installer; the backend never starts or calls them.

## Manual source installation

```bash
git clone https://github.com/PatriceA/octipus.git
cd octipus
(cd rust && cargo build --release --locked --bin octipus --bin octipus-mcp)
export OCTIPUS_SETUP_ADMIN_USER=admin OCTIPUS_SETUP_ADMIN_PASS='choose-a-unique-strong-password'
rust/target/release/octipus setup --non-interactive
bin/octi start
```

`bin/octi` finds the backend at `rust/target/release/octipus`, then on PATH; `OCTIPUS_BIN` overrides both.

## Dependency audits

The web app and the Node.js clients keep their npm dependency trees; the backend's Rust dependencies are checked by `cargo deny`. `npm run audit:all` checks backend, web, and MCP dependencies, including development/build packages. It checks every package even if an earlier audit fails and returns a nonzero status for vulnerabilities or registry errors. It never rewrites the lockfiles. Internet access to the npm audit registry is needed.

The Dependency Audit workflow runs the same check on pull requests, pushes to main, and daily. Dependabot proposes weekly dependency updates. Newly disclosed vulnerabilities can still appear between checks.

A finding with no fixed release can be accepted in `scripts/audit-exceptions.json`. An exception names one advisory, the one package it is in, the only packages it may sit under, the reason, and a review date. Anything else still fails, including a second advisory on the same packages or the same package elsewhere in the tree. An exception past its review date fails the audit until it is extended or removed. There is none today. botbuilder (the Teams channel) pinned zod 3, which has no fix for [GHSA-mrhx-c7xc-m3w5](https://github.com/advisories/GHSA-mrhx-c7xc-m3w5): it now runs on our zod 4, adapted at install by `scripts/patch-botbuilder-zod4.mjs`.

Review reported fixes in the affected package. Do not blindly use `npm audit fix --force`: it can downgrade or break tooling. Three scoped backend overrides remove vulnerable legacy dependencies while retaining the current parent packages:

- `@esbuild-kit/core-utils` uses the root esbuild version, removing the old esbuild pulled in by Drizzle Kit ([advisory](https://github.com/advisories/GHSA-67mh-4wv8-2f99)).
- `mammoth` uses argparse 2, removing the unpatched sprintf-js dependency from its CLI ([advisory](https://github.com/advisories/GHSA-hp3w-g68c-fv3c)).
- `@azure/identity` (under botbuilder) uses `@azure/msal-node` 7.1, past the affected 5.x-7.0 range its own range allows; botbuilder's direct msal-node 2.16 is not affected.

Keep these overrides until the parent dependencies support safe versions themselves. When changing them, verify Drizzle's TypeScript transforms, Mammoth's CLI, document conversion and the Teams channel tests as well as `npm run audit:all`.

## Updates

`octi update` (on an installation that already runs the Rust backend) updates a clean Git-checkout installation from its upstream branch: it fast-forwards, rebuilds `octipus` and `octipus-mcp`, replaces the copies the installer put on PATH, stops a running backend, applies migrations and seeds, and starts the backend again if it was running. `octi update --dry-run` prints the steps without changing anything. It refuses a checkout with local changes or without an upstream. The script is `scripts/update.sh`; it uses no Node.js.

### Upgrading from the Node backend

An installation made before the Rust backend has the Node `octi` (linked to the checkout's `dist/octi`), whose `octi update` cannot build the Rust backend: it pulls the new code and then stops at an npm error. Its checkout has no Rust updater yet, so fast-forward it and run the Rust updater directly, also after such a stopped `octi update`:

```bash
git -C ~/.octipus/app pull --ff-only && bash ~/.octipus/app/scripts/update.sh
```

It fast-forwards and builds the backend while the Node backend keeps running, then stops the Node backend and its supervisor, imports an embedded PGlite data directory into the bundled Postgres (every table is verified; the original stays next to it as `<DATA_DIR>.pglite-backup-<time>`), applies migrations and seeds, relinks `octi` to `bin/octi`, and starts the Rust backend if the Node one was running. The import refuses to run while another process still holds the PGlite directory. Rerunning the installer with `--skip-setup` does the same and also stops a running backend first.

Rerunning the installer with `--skip-setup` / `-SkipSetup` is equivalent and also refreshes the web app from `OCTIPUS_WEB_DIST`.

Back up `.env` together with your database or data directory before updating: `MASTER_KEY` is needed to decrypt the vault. Use the same `OCTIPUS_INSTALL_DIR`, `OCTIPUS_BIN_DIR` and `OCTIPUS_BRANCH` overrides if you installed to a custom location or branch. Updates are in place, not an atomic release switch: if one fails, fix the reported error and run it again before starting.

To intentionally rerun setup, run `octi setup --non-interactive` or the installer without `--skip-setup`. Existing setup preserves storage, ports and secrets; use the existing admin credentials. For an account using TOTP, supply `OCTIPUS_SETUP_TOTP` for that login. Remote setup is explicit: `octi setup --remote http://host:port`.

## Headless setup

Set these variables in your environment or secret manager, then run the installer with `--non-interactive` (or `octipus setup --non-interactive` in a built checkout):

```bash
export OCTIPUS_SETUP_STORAGE=embedded
export OCTIPUS_SETUP_ADMIN_USER=admin
export OCTIPUS_SETUP_ADMIN_PASS='choose-a-unique-strong-password'
export OCTIPUS_SETUP_PROVIDER=ollama
export OCTIPUS_SETUP_MODEL='your-installed-model'
export OCTIPUS_SETUP_BASE_URL=http://localhost:11434
```

For a hosted provider, select its provider ID/model and set `OCTIPUS_SETUP_API_KEY`. For external storage, set `OCTIPUS_SETUP_STORAGE=external` and `OCTIPUS_SETUP_DATABASE_URL` to an existing PostgreSQL database with pgvector. External services are not created by native setup. Optional extras: `OCTIPUS_SETUP_EMBEDDING=local|ollama|openai` (search across documents and memories, only when no embedding model is bound; [RAG.md → Local embeddings](RAG.md#local-embeddings)) and `OCTIPUS_SETUP_IMAGE_MODEL`. Additional variables are documented in [setup-wizard.ts](../scripts/setup-wizard.ts).

## Docker

Docker installation requires Git, Docker with Compose v2, and OpenSSL; host Node/npm is unnecessary:

```bash
git clone https://github.com/PatriceA/octipus.git
cd octipus
bash scripts/install-docker.sh
```

This creates `.env.compose` with random secrets, builds/starts PostgreSQL and Octipus, waits for health, and runs terminal setup inside the container. Keep `.env.compose` with your backups. The defaults are web **3017**, API **3015**, and database **5442** on the host. Open `http://localhost:3017`. Use `docker compose --env-file .env.compose logs`, `stop`, or `up -d` to manage it. Do not replace existing deployment secrets with newly generated ones: for an existing stack, continue using its existing Compose environment file.

The checked-in Compose file also loads `.env.docker` inside the application
container. Keep that template file available in the checkout, or create a
private `.env.docker` with your deployment values, before starting the stack;
`.env.compose` supplies the generated secrets and Compose interpolation. See
[Docker deployment](DOCKER.md) for the two-file detail.

Container tools and local model URLs refer to the container's environment: host CLI logins, host files, and `localhost` model servers are not automatically available. See [DOCKER.md](DOCKER.md).


## Linux desktop identity

`octi desktop` registers the checkout's launcher and Octipus icons under
`$XDG_DATA_HOME` (normally `~/.local/share`). The native binary is `octipus`;
the GTK ID, desktop filename and theme icon name use `cc.octipus.desktop`.
This lets Linux taskbars group the window with its Octipus launcher rather
than a generic application icon. Relaunch an older running desktop client
once after upgrading. A launcher pinned before the upgrade may need to be
unpinned and replaced with the Octipus entry from the application menu.

To refresh the launcher without starting a window, run
`node scripts/install-desktop-entry.mjs` from the checkout. This needs no sudo.
The bundled desktop and window icons are generated from
`web/public/app-icon.png`, the white octopus used by the website.
