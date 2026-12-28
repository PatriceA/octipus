#!/usr/bin/env bash
# Octipus one-shot installer (Rust backend, no Node.js — AGENTS.md D14).
#
# Usage:
#   curl -fsSL https://raw.githubusercontent.com/PatriceA/octipus/main/scripts/install.sh | bash
#
# What it does:
#   1. Downloads the release archive for this OS/CPU from GitHub Releases
#      (latest, or the tag in OCTIPUS_VERSION; OCTIPUS_RELEASE_URL overrides
#      the download directory), verifies its SHA-256 and unpacks it into
#      ~/.octipus/app: binaries, the built web app, migrations, personas, docs.
#      Needs only curl and tar.
#   2. From source instead, with --from-source, when ~/.octipus/app is already
#      a Git checkout, or when no archive matches this platform: needs Git and
#      the Rust toolchain; clones (or fast-forwards) the repo and runs
#      `cargo build --release --locked` (as rust/Dockerfile does; the embedded
#      Postgres bundle of STORAGE_MODE=embedded, decision D1, comes with it).
#      The web app then comes from OCTIPUS_WEB_DIST (a directory or a .tar.gz
#      path/URL holding the built `web/dist`), or is left out.
#   3. Puts `octi`, `octipus` and `octipus-mcp` on PATH.
#   4. Runs `octipus setup --non-interactive` (writes .env, migrates, seeds,
#      creates the admin); with --skip-setup on an existing .env it runs
#      `octipus migrate` and `octipus seed` instead.
#
# Flags (pass after `bash -s --` when piping through curl):
#   --quick            Embedded storage with defaults; asks only for the admin
#                      account, then starts Octipus.
#   --non-interactive  Never prompt: OCTIPUS_SETUP_ADMIN_USER/PASS must be set.
#   --skip-setup       Install and link only.
#   --from-source      Build from a Git checkout instead of downloading.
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
# Idempotent: re-running updates (download or fast-forward and rebuild) and
# re-runs setup, which reuses the existing .env.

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
INSTALL_DIR="${INSTALL_DIR%/}" # the staging dir $INSTALL_DIR.new.* must be a sibling
BRANCH="${OCTIPUS_BRANCH:-main}"
TARGET_BIN_DIR="${OCTIPUS_BIN_DIR:-$HOME/.local/bin}"

WANT_DESKTOP="${OCTIPUS_DESKTOP:-}"
NON_INTERACTIVE=0
FROM_SOURCE=0
QUICK=0
SKIP_SETUP=0
START=0
for arg in "$@"; do
  case "$arg" in
    --desktop) WANT_DESKTOP=1 ;;
    --non-interactive) NON_INTERACTIVE=1 ;;
    --quick) QUICK=1; START=1 ;;
    --skip-setup) SKIP_SETUP=1 ;;
    --from-source) FROM_SOURCE=1 ;;
    --start) START=1 ;;
    --help|-h)
      echo 'Usage: install.sh [--quick] [--desktop] [--non-interactive] [--skip-setup] [--start] [--from-source]'
      echo 'Downloads a release (curl, tar); --from-source needs Git and Rust (https://rustup.rs). No Node.js.'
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

for tool in curl tar; do
  command -v "$tool" >/dev/null 2>&1 || { err "$tool is required. Install it and retry."; exit 1; }
done

# ─── Release archive ───────────────────────────────────────────────────────
# Fetched and verified before anything is asked or written. Only a missing
# archive (HTTP 404: no build for this platform, or a release without assets)
# falls back to the source build; any other download failure, a missing
# checksum or a mismatch stops the install.
# A release install: what this installer unpacked. The marker is written
# before the first swap, so even an interrupted first install is recognised.
release_install() {
  [ -f "$INSTALL_DIR/.octipus-release" ] && [ ! -d "$INSTALL_DIR/.git" ]
}
not_empty() { [ -d "$INSTALL_DIR" ] && [ -n "$(ls -A "$INSTALL_DIR")" ]; }
STAGE=""
if [ "$FROM_SOURCE" = 0 ] && [ ! -d "$INSTALL_DIR/.git" ]; then
  if not_empty && ! release_install; then
    err "$INSTALL_DIR is not empty and is not an Octipus installation; nothing installed."
    err 'Choose another directory with OCTIPUS_INSTALL_DIR or empty it.'
    exit 1
  fi
  case "$OS-$(uname -m)" in
    linux-x86_64) TRIPLE=x86_64-unknown-linux-gnu ;;
    linux-aarch64|linux-arm64) TRIPLE=aarch64-unknown-linux-gnu ;;
    darwin-arm64) TRIPLE=aarch64-apple-darwin ;;
    *) TRIPLE="" ;;
  esac
  if [ -n "${OCTIPUS_VERSION:-}" ]; then base="download/$OCTIPUS_VERSION"; else base=latest/download; fi
  curl_opts=(-fsSL --retry 3)
  # HTTPS only, unless the download directory was given explicitly (a mirror, tests).
  [ -n "${OCTIPUS_RELEASE_URL:-}" ] || curl_opts+=(--proto '=https' --proto-redir '=https')
  RELEASE_URL="${OCTIPUS_RELEASE_URL:-https://github.com/PatriceA/octipus/releases/$base}"
  asset="octipus-$TRIPLE.tar.gz"
  tmp=$(mktemp -d)
  new=""
  trap 'rm -rf "$tmp" ${new:+"$new"}' EXIT
  # curl's own error is shown only for a hard failure, not before the 404 fallback.
  fetch() { rc=0; code=$(curl "${curl_opts[@]}" -w '%{http_code}' -o "$2" "$1" 2>"$tmp/curl.err") || rc=$?; }
  rc=0; code=404
  [ -z "$TRIPLE" ] || fetch "$RELEASE_URL/$asset" "$tmp/$asset"
  if [ "$rc" = 0 ] && [ -n "$TRIPLE" ]; then
    fetch "$RELEASE_URL/$asset.sha256" "$tmp/$asset.sha256"
    [ "$rc" = 0 ] || { cat "$tmp/curl.err" >&2; err "The release has $asset but no readable $asset.sha256 (curl exit $rc, HTTP $code); nothing installed."; exit 1; }
    want=$(cut -d' ' -f1 < "$tmp/$asset.sha256")
    if command -v sha256sum >/dev/null 2>&1; then have=$(sha256sum "$tmp/$asset" | cut -d' ' -f1)
    else have=$(shasum -a 256 "$tmp/$asset" | cut -d' ' -f1); fi
    [ -n "$want" ] && [ "$want" = "$have" ] || { err "Checksum mismatch for $asset; nothing installed."; exit 1; }
    STAGE="$tmp/$asset"
    ok "Downloaded and verified $asset"
  elif [ "$code" = 404 ] || [ "$rc" = 37 ]; then # 37: file:// not found
    warn "No release archive for $OS $(uname -m) at $RELEASE_URL; building from source."
  else
    cat "$tmp/curl.err" >&2
    err "Downloading $RELEASE_URL/$asset failed (curl exit $rc, HTTP $code); nothing installed."
    err 'Check the network and retry, or build from source with --from-source.'
    exit 1
  fi
fi

if [ -z "$STAGE" ]; then
  # Never clone into a release install or another populated directory.
  if [ ! -d "$INSTALL_DIR/.git" ] && not_empty; then
    if release_install; then
      err "$INSTALL_DIR is a release installation; no archive to update it from. Install from source into an empty OCTIPUS_INSTALL_DIR, or retry once the release has one."
    else
      err "$INSTALL_DIR is not empty and is not a Git checkout; nothing installed."
    fi
    exit 1
  fi
  for tool in git cargo; do
    if ! command -v "$tool" >/dev/null 2>&1; then
      [ "$tool" = cargo ] && err "Rust toolchain not found. Install it from https://rustup.rs and re-run." \
        || err "$tool is required. Install it and retry."
      exit 1
    fi
  done
  ok "cargo: $(cargo --version)"
fi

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

# ─── Unpack the release, or clone/update the checkout ─────────────────────
if [ -n "$STAGE" ]; then
  mkdir -p "${INSTALL_DIR:?}" "$TARGET_BIN_DIR"
  # Unpack next to the install (same filesystem), then swap each shipped tree
  # with two renames: an interrupted install leaves at most one tree as
  # <name>.old, which the next run replaces. .env, data and plugins stay.
  new=$(mktemp -d "${INSTALL_DIR:?}.new.XXXXXX")
  tar --no-same-owner -xzf "$STAGE" -C "$new"
  for b in octipus octipus-mcp; do
    install -m 755 "$new/bin/$b" "$TARGET_BIN_DIR/$b.new"
    rm -f "$new/bin/$b"
  done
  # Marks the directory as ours before anything in it changes; an
  # interrupted run is then recognised and finished by the next one.
  : > "$INSTALL_DIR/.octipus-release"
  for d in web/dist rust/crates/octipus-db/migrations personas docs scripts package.json bin VERSION; do
    mkdir -p "$(dirname "$INSTALL_DIR/$d")"
    rm -rf "${INSTALL_DIR:?}/$d.old"
    if [ -e "$INSTALL_DIR/$d" ]; then mv "$INSTALL_DIR/$d" "$INSTALL_DIR/$d.old"; fi
    mv "$new/$d" "$INSTALL_DIR/$d"
    rm -rf "${INSTALL_DIR:?}/$d.old"
  done
  ok "Release $(cat "$INSTALL_DIR/VERSION") unpacked in $INSTALL_DIR"
elif [ -d "$INSTALL_DIR/.git" ]; then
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
ok "App directory: $INSTALL_DIR"

# A non-purge `octi uninstall` stashes the old .env (MASTER_KEY): restore it
# so the vault stays decryptable.
BACKUP_ENV="$HOME/.octipus/.env.uninstall-backup"
if [ -f "$BACKUP_ENV" ] && [ ! -f .env ]; then
  cp "$BACKUP_ENV" .env
  chmod 600 .env
  ok "Restored secrets from previous install ($BACKUP_ENV)"
fi

# ─── Backend binaries ──────────────────────────────────────────────────────
if [ -z "$STAGE" ]; then
  say "Building the backend (cargo build --release; the first build takes a while)..."
  (cd rust && cargo build --release --locked --bin octipus --bin octipus-mcp)
  RELEASE_DIR="${CARGO_TARGET_DIR:-$INSTALL_DIR/rust/target}/release"
  case "$RELEASE_DIR" in /*) ;; *) RELEASE_DIR="$INSTALL_DIR/rust/$RELEASE_DIR" ;; esac
  mkdir -p "$TARGET_BIN_DIR"
  for b in octipus octipus-mcp; do install -m 755 "$RELEASE_DIR/$b" "$TARGET_BIN_DIR/$b.new"; done
fi
for b in octipus octipus-mcp; do mv -f "$TARGET_BIN_DIR/$b.new" "$TARGET_BIN_DIR/$b"; done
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
printf 'App: %s\nCLI: %s/octi\n' "$INSTALL_DIR" "$TARGET_BIN_DIR"
case ":$ORIG_PATH:" in *":$TARGET_BIN_DIR:"*) ;; *) printf 'Add to PATH: export PATH="%s:$PATH"\n' "$TARGET_BIN_DIR" ;; esac
port=$(grep -s '^API_PORT=' .env | cut -d= -f2 || true)
echo "Next: octi start, then open http://localhost:${port:-3005} (the backend serves the web app) and log in."
echo 'Use octi doctor, octi status, octi logs, octi stop, octi update.'
