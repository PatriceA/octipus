# Install Octipus

## Before you start

- Linux, macOS or WSL2 with Bash, curl and tar. The one-command installer downloads a prebuilt release; installing, running and updating the backend (the Rust `octipus` binary) needs no Node.js. On Windows, Octipus runs inside WSL2 or Docker; the backend does not run natively on Windows.
- Only for a source build (`--from-source`, or a platform without a release archive): Git 2.31 or newer, a C/C++ toolchain and the Rust 1.101.0 toolchain (`cargo`, from [rustup.rs](https://rustup.rs)).
- A model: an API key for a hosted provider, or a running Ollama with a downloaded model. Embedded storage (the default) runs a bundled PostgreSQL with pgvector inside the data directory; it needs no Docker, PostgreSQL, Redis or Valkey. The bundle is part of the `octipus` binary.
- Vendor CLI subscriptions are another option: install and authenticate the vendor CLI separately, then add its CLI model in Models. If other people will use this install, read [Subscription logins and provider terms](CLI-AGENTS.md#subscription-logins-and-provider-terms) first.

## One-command installer

On Linux, macOS, or WSL, set the model provider first. This example uses a
running Ollama instance and a downloaded model.

```bash
curl -fsSL https://raw.githubusercontent.com/PatriceA/octipus/main/scripts/install.sh |
  OCTIPUS_SETUP_PROVIDER=ollama OCTIPUS_SETUP_MODEL='your-installed-model' bash -s -- --quick
```

On Windows, install WSL2 with `wsl --install` and run the installer in its
Linux shell. If you installed a web bundle, open the URL printed by the
installer in your Windows browser. Docker is also supported.

`--quick` uses embedded storage with the default data directory, host and port, asks only for the administrator's username and password, and finishes by starting the backend. Embedded storage needs the bundled PostgreSQL, which is built for Linux x86_64 only; on other platforms (macOS, ARM Linux) the installer stops before installing and asks for `OCTIPUS_SETUP_STORAGE=external` with `OCTIPUS_SETUP_DATABASE_URL`, or use Docker. Existing Node installations are upgraded as described in [Upgrading from the Node backend](#upgrading-from-the-node-backend).

The installer downloads `octipus-<target>.tar.gz` and its `.sha256` from the latest GitHub Release (`OCTIPUS_VERSION=v0.9.0` picks a tag; `OCTIPUS_RELEASE_URL` replaces the download directory, for a mirror), refuses an archive whose checksum does not match, and unpacks it into `~/.octipus/app`: the web app (`web/dist`), the database migrations, the personas, the product docs and the `octi` launcher. It installs `octipus` and `octipus-mcp` into `~/.local/bin` and links `octi` there. The Linux x86_64 download is about 170 MB and the installation takes about 330 MB on disk (the `octipus` binary with its bundled PostgreSQL is 270 MB of it), plus the data directory (about 200 MB for a fresh embedded database); it finishes in seconds plus the download time. Archives are built for Linux x86_64 (`x86_64-unknown-linux-gnu`, glibc 2.36 or newer) and, when those release builds succeed, for ARM Linux (`aarch64-unknown-linux-gnu`) and Apple Silicon macOS (`aarch64-apple-darwin`). Releases up to v0.8.0 carry no archive; until a newer release is published the installer builds from source.

The `.sha256` file comes from the same release as the archive, so it only proves that the download is complete and unchanged in transit; it does not prove who built it. Each archive also carries a signed build-provenance attestation from the release workflow. To check that an archive was built by this repository's release workflow, download it and run `gh attestation verify octipus-x86_64-unknown-linux-gnu.tar.gz --repo PatriceA/octipus` (GitHub CLI; the installer itself does not need it). Downloads use HTTPS only, unless you set `OCTIPUS_RELEASE_URL` yourself.

The installer builds from source instead when you pass `--from-source`, when `~/.octipus/app` is already a Git checkout (an earlier source installation keeps updating from source), or when the release has no archive for your platform (HTTP 404). Any other download failure, or an archive without its `.sha256`, stops the installer instead. It never clones into a release installation or another non-empty directory: to switch a release installation to source, install into an empty `OCTIPUS_INSTALL_DIR`. It then clones `main` into `~/.octipus/app`, or fast-forwards an existing clone, and compiles `octipus` and `octipus-mcp` with `cargo build --release --locked`. A source build needs about 5.5 GB of disk (Rust toolchain 0.7 GB, crate sources 1 GB, build directory 3.1 GB), up to 10 GB of RAM, and about ten minutes on a 24-core machine (longer on smaller ones). It installs the web app only when `OCTIPUS_WEB_DIST` names a built one.

Both paths then run `octipus setup --non-interactive`. Setup writes `.env` (secrets, storage, host and port), applies the database migrations and system seeds, starts the backend temporarily, creates the administrator and the provider settings, and stops it again.

The backend serves the web app on its own port from `web/dist`. `OCTIPUS_WEB_DIST` replaces it with a built web app as a directory or a `.tar.gz` path or URL; its files may sit at the top level or in one `dist/` directory. A source installation without it, and without an existing `web/dist` in the checkout, serves the API only.

```bash
octi start           # migrations are already applied; starts the backend
# Open http://localhost:3005 and log in with the setup account.
octi doctor
octi status
octi logs
octi stop
```

Flags: `--quick`; `--start` starts the backend after setup; `--skip-setup` installs only (on an existing `.env` it applies migrations and seeds); `--non-interactive` never prompts and reads the `OCTIPUS_SETUP_*` variables (see Headless setup); `--desktop` also installs the desktop client's Tauri system libraries; `--from-source` builds from a Git checkout instead of downloading. Pass flags after `bash -s --`. Without `--non-interactive`, the installer asks for the administrator account on the terminal unless `OCTIPUS_SETUP_ADMIN_USER` and `OCTIPUS_SETUP_ADMIN_PASS` are set.

## Manual source installation

```bash
git clone https://github.com/PatriceA/octipus.git
cd octipus
(cd rust && cargo build --release --locked --bin octipus --bin octipus-mcp)
```

For the browser UI, build the static bundle from the checkout. Use a supported
Node.js release (24.22.1+ on the 24.x line or 26.12.1+ on the 26.x line).
Run the following from the repository root.

```bash
npm ci --include=dev --ignore-scripts
npm --prefix web ci --include=dev
npm --prefix web run build
```

This puts the bundle in `web/dist`, which the Rust backend serves on its API
port. To install this bundle into a different checkout, pass the absolute path
to `web/dist` in `OCTIPUS_WEB_DIST` when running the installer.

Set up a [model provider](#headless-setup), then run these commands from the
repository root to create the administrator and start the backend.

```bash
(
  read -r -p 'Admin username: ' OCTIPUS_SETUP_ADMIN_USER
  read -r -s -p 'Admin password: ' OCTIPUS_SETUP_ADMIN_PASS
  printf '\n'
  export OCTIPUS_SETUP_ADMIN_USER OCTIPUS_SETUP_ADMIN_PASS
  rust/target/release/octipus setup --non-interactive
) && bin/octi start
```

The example uses Bash. On macOS or ARM Linux, set
`OCTIPUS_SETUP_STORAGE=external` and `OCTIPUS_SETUP_DATABASE_URL` first.
`bin/octi` finds the backend at `rust/target/release/octipus`, then on PATH.
`OCTIPUS_BIN` overrides both.

## Clients

- Open [http://localhost:3005](http://localhost:3005) or run `octi open` after
  starting a native backend with a web bundle. The browser only needs the
  address of the server.
- For `octi tui` and `octi edit`, install a supported Node.js release and run
  `npm ci` in the Octipus checkout. Run either command from your project
  directory to use that directory in the session.
- For `octi desktop`, install Node.js and the desktop build dependencies with
  `scripts/install-desktop-deps.sh`. Launch from the checkout with
  `bin/octi desktop` and choose the backend URL when prompted.

## Dependency audits

Run `cargo deny check` from `rust/` for Rust dependencies. The npm audit
checks the root client/tooling and `web/` lockfiles, including development
dependencies. Run `npm run audit:all` from the repository root. See the [audit
policy](../scripts/audit-allowlist.README.md) for exceptions and review dates.

## Updates

On a release-archive installation, `octi update` reruns the installer with `--skip-setup`: it downloads the latest release over the installed one (keeping `.env`), stops a running backend, applies migrations and seeds, and starts it again if it was running.

On a source installation, `octi update` (on an installation that already runs the Rust backend) updates a clean Git-checkout installation from its upstream branch: it fast-forwards, rebuilds `octipus` and `octipus-mcp`, replaces the copies the installer put on PATH, stops a running backend, applies migrations and seeds, and starts the backend again if it was running. `octi update --dry-run` prints the steps without changing anything. It refuses a checkout with local changes or without an upstream. The script is `scripts/update.sh`; it uses no Node.js.

### Upgrading from the Node backend

An installation made before the Rust backend has the Node `octi` (linked to the checkout's `dist/octi`), whose `octi update` cannot build the Rust backend: it pulls the new code and then stops at an npm error. Its checkout has no Rust updater yet, so fast-forward it and run the Rust updater directly, also after such a stopped `octi update`:

```bash
git -C ~/.octipus/app pull --ff-only && bash ~/.octipus/app/scripts/update.sh
```

It fast-forwards and builds the backend while the Node backend keeps running, then stops the Node backend and its supervisor, imports an embedded PGlite data directory into the bundled Postgres (every table is verified; the original stays next to it as `<DATA_DIR>.pglite-backup-<time>`), applies migrations and seeds, relinks `octi` to `bin/octi`, and starts the Rust backend if the Node one was running. The import refuses to run while another process still holds the PGlite directory. A PGlite directory from Octipus v0.1 or v0.2 (PGlite 0.3, a Postgres 17 cluster) is no longer imported by default: the default build leaves out the 29 MB Postgres 17 server that the import needs, and `octipus migrate` stops with a message naming the feature. No release tag contains that server. To upgrade such an installation, build the backend with `cd rust && cargo build --release --locked --features legacy-pglite-import --bin octipus --bin octipus-mcp` first, then run the updater with `OCTIPUS_SKIP_BUILD=1`. Rerunning the installer with `--skip-setup` does the same and also stops a running backend first.

To refresh the web bundle during an upgrade, set `OCTIPUS_WEB_DIST` and rerun
the native installer with `--skip-setup`.

Back up `.env` together with your database or data directory before updating: `MASTER_KEY` is needed to decrypt the vault. Use the same `OCTIPUS_INSTALL_DIR`, `OCTIPUS_BIN_DIR` and `OCTIPUS_BRANCH` overrides if you installed to a custom location or branch. Updates are in place, not an atomic release switch: if one fails, fix the reported error and run it again before starting.

To intentionally rerun setup, run `octi setup --non-interactive` or the installer without `--skip-setup`. Existing setup preserves storage, ports and secrets; use the existing admin credentials. For an account using TOTP, supply `OCTIPUS_SETUP_TOTP` for that login. Remote setup is explicit: `octi setup --remote http://host:port`.

## The first account

The first account becomes the administrator. Create it on the machine the
server runs on, at `http://localhost:<port>` or `http://127.0.0.1:<port>`
(the installer and `octipus setup` do), and nothing else is asked. From
another machine, through a reverse proxy, or under another name for this
machine, the registration form also asks for a **setup code**: the server writes it to its log at start while
no account exists, in a line that begins `No account yet`
(`docker compose logs octipus | grep -i setup_code` with Docker). The code
changes at every start and means nothing once the account exists. For
`octipus setup --non-interactive` against a server elsewhere, set
`OCTIPUS_SETUP_CODE`.

The server listens on `127.0.0.1` by default. To reach it from other machines,
set `API_HOST=0.0.0.0` (with Docker Compose, `OCTIPUS_BIND=0.0.0.0`), ideally
after the first account exists and behind a reverse proxy with TLS. See
[TRUST.md](TRUST.md) for what a fresh install allows.

## Headless setup

Set `OCTIPUS_SETUP_ADMIN_PASS` through your secret manager. Set the following values for embedded storage with Ollama, then run the installer with `--non-interactive` (or `octipus setup --non-interactive` in a built checkout):

```bash
export OCTIPUS_SETUP_STORAGE=embedded
export OCTIPUS_SETUP_ADMIN_USER=admin
export OCTIPUS_SETUP_PROVIDER=ollama
export OCTIPUS_SETUP_MODEL='your-installed-model'
export OCTIPUS_SETUP_BASE_URL=http://localhost:11434
```

For a hosted provider, select its provider ID/model and set `OCTIPUS_SETUP_API_KEY`. For external storage, set `OCTIPUS_SETUP_STORAGE=external` and `OCTIPUS_SETUP_DATABASE_URL` to an existing PostgreSQL database with pgvector. External services are not created by native setup. Optional extras: `OCTIPUS_SETUP_EMBEDDING=local|ollama|openai` (search across documents and memories, only when no embedding model is bound; [RAG.md → Local embeddings](RAG.md#local-embeddings)) and `OCTIPUS_SETUP_IMAGE_MODEL`. See the [Rust setup implementation](../rust/crates/octipus-cli/src/setup.rs) for additional inputs.

## Docker

Docker installation requires Git, Docker with Compose v2, and OpenSSL. Follow
[Docker deployment](DOCKER.md#quick-start) to start the stack and configure
the administrator account. The application serves the web UI and API on host
port **3017**. The API also remains reachable on **3015**, and PostgreSQL maps
to **5442** by default. Keep the Compose environment file with your backups.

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

**Last updated 2026-12-21.** Checked installer, updater and setup source. Installation and upgrade were not run.
