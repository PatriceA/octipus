#!/usr/bin/env bash
# Octipus one-shot installer (Rust backend, no Node.js — AGENTS.md D14).
#
# Usage:
#   curl -fsSL https://raw.githubusercontent.com/PatriceA/octipus/main/scripts/install.sh | bash
#
# What it does:
#   1. Checks prerequisites: git, curl and the Rust toolchain (cargo).
#   2. Clones the repo into ~/.octipus/app, or fast-forwards an existing clone.
#   3. Builds the backend binaries `octipus` and `octipus-mcp` with
#      `cargo build --release --locked` (as rust/Dockerfile does; the embedded
#      Postgres bundle of STORAGE_MODE=embedded, decision D1, comes with it).
#   4. Installs the prebuilt web app (OCTIPUS_WEB_DIST: a directory or a
#      .tar.gz path/URL holding the built `web/dist`); the backend serves it
#      on its own port.
#   5. Puts `octi`, `octipus` and `octipus-mcp` on PATH.
#   6. Runs `octipus setup --non-interactive` (writes .env, migrates, seeds,
#      creates the admin); with --skip-setup on an existing .env it runs
#      `octipus migrate` and `octipus seed` instead.
#
# Flags (pass after `bash -s --` when piping through curl):
#   --quick            Embedded storage with defaults; asks only for the admin
#                      account, then starts Octipus.
#   --non-interactive  Never prompt: OCTIPUS_SETUP_ADMIN_USER/PASS must be set.
#   --skip-setup       Build and link only.
#   --start            Start the backend after setup (`octi start`).
#   --desktop          Also install the desktop client's build dependencies
#                      (Tauri system libraries). Optional client, not backend.
#
# Storage: embedded by default. For an external Postgres set
# OCTIPUS_SETUP_STORAGE=external and OCTIPUS_SETUP_DATABASE_URL.
#
# Clients: the terminal (`octi tui`, `octi edit`) and desktop clients are
# separate and optional; they need Node.js as clients and are not installed
# here. The backend, this installer and the updater use no Node.js.
#
# Idempotent: re-running fast-forwards, rebuilds and re-runs setup, which
# reuses the existing .env.

set -euo pipefail
umask 077
# Every OCTIPUS_SETUP_* value (admin account, provider API key, database URL)
# moves out of the environment into shell variables: Git, Cargo, build
# scripts and the backend must not inherit them; only `octipus setup` gets them.
admin_user="${OCTIPUS_SETUP_ADMIN_USER:-}"
admin_pass="${OCTIPUS_SETUP_ADMIN_PASS:-}"
storage="${OCTIPUS_SETUP_STORAGE:-}"
setup_env=()
for v in $(compgen -e | grep '^OCTIPUS_SETUP_' || true); do
  case "$v" in OCTIPUS_SETUP_ADMIN_USER|OCTIPUS_SETUP_ADMIN_PASS|OCTIPUS_SETUP_STORAGE) ;; *) setup_env+=("$v=${!v}") ;; esac
  unset "$v"
done

REPO_URL="${OCTIPUS_REPO:-https://github.com/PatriceA/octipus.git}"
INSTALL_DIR="${OCTIPUS_INSTALL_DIR:-$HOME/.octipus/app}"
BRANCH="${OCTIPUS_BRANCH:-main}"
TARGET_BIN_DIR="${OCTIPUS_BIN_DIR:-$HOME/.local/bin}"

WANT_DESKTOP="${OCTIPUS_DESKTOP:-}"
NON_INTERACTIVE=0
QUICK=0
SKIP_SETUP=0
START=0
for arg in "$@"; do
  case "$arg" in
    --desktop) WANT_DESKTOP=1 ;;
    --non-interactive) NON_INTERACTIVE=1 ;;
    --quick) QUICK=1; START=1 ;;
    --skip-setup) SKIP_SETUP=1 ;;
    --start) START=1 ;;
    --help|-h)
      echo 'Usage: install.sh [--quick] [--desktop] [--non-interactive] [--skip-setup] [--start]'
      echo 'Requires Git, curl and the Rust toolchain (https://rustup.rs). No Node.js.'
      exit 0 ;;
    *) echo "Unknown option: $arg" >&2; exit 2 ;;
  esac
done
[ -n "${CI:-}" ] && NON_INTERACTIVE=1

if [ -t 1 ]; then
  BOLD="\033[1m"; GREEN="\033[32m"; YELLOW="\033[33m"; RED="\033[31m"; NC="\033[0m"
else
  BOLD=""; GREEN=""; YELLOW=""; RED=""; NC=""
fi
say() { printf "${BOLD}%s${NC}\n" "$1"; }
ok()  { printf "${GREEN}✓${NC} %s\n" "$1"; }
warn(){ printf "${YELLOW}!${NC} %s\n" "$1"; }
err() { printf "${RED}✗${NC} %s\n" "$1" 1>&2; }

case "$(uname -s)" in
  Linux*)  OS=linux ;;
  Darwin*) OS=darwin ;;
  *) err "Unsupported platform: $(uname -s). Windows: run scripts/install.ps1."; exit 1 ;;
esac
ok "Platform: $OS"

# Embedded storage needs the Postgres bundle, pinned for Linux x86_64 only
# (rust/bin/octipus/build.rs PINS). Refuse it here, before anything is built
# or written, rather than at migration.
[ "$QUICK" = 1 ] && storage="${storage:-embedded}"
if [ "$storage" = embedded ] && [ "$SKIP_SETUP" = 0 ] && ! { [ "$OS" = linux ] && [ "$(uname -m)" = x86_64 ]; }; then
  err "Embedded storage (--quick) is available on Linux x86_64 only, not $OS $(uname -m)."
  err 'Use an external PostgreSQL with pgvector: OCTIPUS_SETUP_STORAGE=external OCTIPUS_SETUP_DATABASE_URL=postgresql://..., or the Docker image (docs/INSTALLATION.md).'
  exit 1
fi

for tool in git curl cargo; do
  if ! command -v "$tool" >/dev/null 2>&1; then
    [ "$tool" = cargo ] && err "Rust toolchain not found. Install it from https://rustup.rs and re-run." \
      || err "$tool is required. Install it and retry."
    exit 1
  fi
done
ok "cargo: $(cargo --version)"

# Admin account for setup: from OCTIPUS_SETUP_ADMIN_USER/PASS, else asked on
# the terminal (curl | bash occupies stdin, so read /dev/tty); captured at the
# top, see admin_user.
if [ "$SKIP_SETUP" = 0 ] && [ -z "$admin_user$admin_pass" ]; then
  if [ "$NON_INTERACTIVE" = 1 ] || ! { exec 3</dev/tty; } 2>/dev/null; then
    err 'Set OCTIPUS_SETUP_ADMIN_USER and OCTIPUS_SETUP_ADMIN_PASS, or use --skip-setup.'
    exit 1
  fi
  printf 'Admin username: '; IFS= read -r admin_user <&3
  printf 'Admin password: '; IFS= read -rs admin_pass <&3; echo
  exec 3<&-
fi
[ -z "$storage" ] || setup_env+=("OCTIPUS_SETUP_STORAGE=$storage")

# ─── Clone or update ───────────────────────────────────────────────────────
if [ -d "$INSTALL_DIR/.git" ]; then
  if [ -n "$(git -C "$INSTALL_DIR" status --porcelain --untracked-files=no)" ]; then
    err 'Existing checkout has local changes. Commit or stash them before updating.'
    exit 1
  fi
  say "Found existing checkout at $INSTALL_DIR — pulling latest..."
  git -C "$INSTALL_DIR" fetch origin "$BRANCH" --quiet
  git -C "$INSTALL_DIR" checkout "$BRANCH" --quiet
  git -C "$INSTALL_DIR" pull --quiet --ff-only origin "$BRANCH"
else
  mkdir -p "$(dirname "$INSTALL_DIR")"
  say "Cloning $REPO_URL → $INSTALL_DIR"
  git clone --branch "$BRANCH" --depth 1 "$REPO_URL" "$INSTALL_DIR"
fi
cd "$INSTALL_DIR"
ok "Repository ready at $INSTALL_DIR"

# A non-purge `octi uninstall` stashes the old .env (MASTER_KEY): restore it
# so the vault stays decryptable.
BACKUP_ENV="$HOME/.octipus/.env.uninstall-backup"
if [ -f "$BACKUP_ENV" ] && [ ! -f .env ]; then
  cp "$BACKUP_ENV" .env
  chmod 600 .env
  ok "Restored secrets from previous install ($BACKUP_ENV)"
fi

# ─── Backend binaries ──────────────────────────────────────────────────────
say "Building the backend (cargo build --release; the first build takes a while)..."
(cd rust && cargo build --release --locked --bin octipus --bin octipus-mcp)
RELEASE_DIR="${CARGO_TARGET_DIR:-$INSTALL_DIR/rust/target}/release"
case "$RELEASE_DIR" in /*) ;; *) RELEASE_DIR="$INSTALL_DIR/rust/$RELEASE_DIR" ;; esac
mkdir -p "$TARGET_BIN_DIR"
for b in octipus octipus-mcp; do
  install -m 755 "$RELEASE_DIR/$b" "$TARGET_BIN_DIR/$b.new"
  mv -f "$TARGET_BIN_DIR/$b.new" "$TARGET_BIN_DIR/$b"
done
ln -sf "$INSTALL_DIR/bin/octi" "$TARGET_BIN_DIR/octi"
ORIG_PATH=$PATH
export PATH="$TARGET_BIN_DIR:$PATH"
# bin/octi prefers the checkout's build; point it at the installed copy.
export OCTIPUS_BIN="$TARGET_BIN_DIR/octipus"
ok "octi, octipus and octipus-mcp installed in $TARGET_BIN_DIR"

# ─── Web app (prebuilt) ────────────────────────────────────────────────────
if [ -n "${OCTIPUS_WEB_DIST:-}" ]; then
  rm -rf web/dist.new && mkdir -p web/dist.new
  case "$OCTIPUS_WEB_DIST" in
    http://*|https://*) curl -fsSL "$OCTIPUS_WEB_DIST" | tar -xz -C web/dist.new ;;
    *.tar.gz|*.tgz) tar -xzf "$OCTIPUS_WEB_DIST" -C web/dist.new ;;
    *) cp -R "$OCTIPUS_WEB_DIST/." web/dist.new/ ;;
  esac
  # Accept a tarball that wraps the files in one `dist/` directory.
  src=web/dist.new
  [ -f "$src/index.html" ] || src=web/dist.new/dist
  [ -f "$src/index.html" ] || { rm -rf web/dist.new; err "OCTIPUS_WEB_DIST has no index.html"; exit 1; }
  rm -rf web/dist && mv "$src" web/dist && rm -rf web/dist.new
  ok "Web app installed in $INSTALL_DIR/web/dist"
elif [ -f web/dist/index.html ]; then
  ok "Web app: $INSTALL_DIR/web/dist"
else
  warn "No prebuilt web app: the backend serves the API only. Set OCTIPUS_WEB_DIST to a built web/dist (directory or .tar.gz) and re-run."
fi

# ─── Desktop client build dependencies (opt-in) ────────────────────────────
if [ -n "$WANT_DESKTOP" ]; then
  say "Installing desktop client dependencies (Tauri system libraries)..."
  bash scripts/install-desktop-deps.sh
  ok "Desktop dependencies installed"
fi

# ─── Stop a running backend ────────────────────────────────────────────────
# It holds the database: an embedded one (the Node backend's PGlite data
# directory included) must not be migrated or imported under a live writer.
# `octipus stop` stops this checkout's backend and supervisor, Node or Rust.
pid=$(cat "$HOME/.octipus/backend.pid" 2>/dev/null || true)
if [ -n "$pid" ] && kill -0 "$pid" 2>/dev/null; then
  say "Stopping the running backend (PID $pid) before migrating..."
  "$OCTIPUS_BIN" stop
  START=1
fi

# ─── Setup: .env, migrations, seeds, admin ─────────────────────────────────
if [ "$SKIP_SETUP" = 0 ]; then
  say "Running setup (storage, secrets, migrations, admin)..."
  env ${setup_env[@]+"${setup_env[@]}"} \
    OCTIPUS_SETUP_ADMIN_USER="$admin_user" OCTIPUS_SETUP_ADMIN_PASS="$admin_pass" \
    "$OCTIPUS_BIN" setup --non-interactive
elif [ -f .env ]; then
  say "Applying migrations and seeds..."
  "$OCTIPUS_BIN" migrate
  "$OCTIPUS_BIN" seed
fi
if [ "$START" = 1 ]; then
  [ -f .env ] || { err 'Run setup before starting Octipus.'; exit 1; }
  "$TARGET_BIN_DIR/octi" start
fi

ok "Installation complete."
printf 'Checkout: %s\nCLI: %s/octi\n' "$INSTALL_DIR" "$TARGET_BIN_DIR"
case ":$ORIG_PATH:" in *":$TARGET_BIN_DIR:"*) ;; *) printf 'Add to PATH: export PATH="%s:$PATH"\n' "$TARGET_BIN_DIR" ;; esac
port=$(grep -s '^API_PORT=' .env | cut -d= -f2 || true)
echo "Next: octi start, then open http://localhost:${port:-3005} (the backend serves the web app) and log in."
echo 'Use octi doctor, octi status, octi logs, octi stop, octi update.'
