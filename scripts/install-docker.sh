#!/usr/bin/env bash
# Run from a checkout. No host Node/npm required.
set +x # Setup credentials must stay out of shell tracing.
set -euo pipefail
umask 077

admin_user=${OCTIPUS_SETUP_ADMIN_USER:-}
admin_pass=${OCTIPUS_SETUP_ADMIN_PASS:-}
provider=${OCTIPUS_SETUP_PROVIDER:-}
provider_key=${OCTIPUS_SETUP_API_KEY:-}
base_url=${OCTIPUS_SETUP_BASE_URL:-}
setup_env=()
setup_flags=(
  -e OCTIPUS_SETUP_ADMIN_USER -e OCTIPUS_SETUP_ADMIN_PASS -e OCTIPUS_SETUP_PROVIDER
  -e OCTIPUS_SETUP_API_KEY -e OCTIPUS_SETUP_BASE_URL
)
while IFS= read -r name; do
  case "$name" in
    OCTIPUS_SETUP_ADMIN_USER|OCTIPUS_SETUP_ADMIN_PASS|OCTIPUS_SETUP_PROVIDER|OCTIPUS_SETUP_API_KEY|OCTIPUS_SETUP_BASE_URL) ;;
    OCTIPUS_SETUP_*) setup_env+=("$name=${!name}"); setup_flags+=(-e "$name") ;;
    *) continue ;;
  esac
  unset "$name"
done < <(compgen -e)

cd "$(dirname "$0")/.."
command -v docker >/dev/null || { echo 'Install Docker Engine/Desktop with Compose v2 first.' >&2; exit 1; }
docker compose version >/dev/null
docker info >/dev/null

if [ -t 0 ]; then
  [ -n "$admin_user" ] || IFS= read -r -p 'Admin username: ' admin_user
  if [ -z "$admin_pass" ]; then
    IFS= read -r -s -p 'Admin password: ' admin_pass
    printf '\n'
  fi
  [ -n "$provider" ] || IFS= read -r -p 'Model provider [openai] (e.g. anthropic, ollama, litellm): ' provider
fi
if [ -z "$admin_user" ] || [ -z "$admin_pass" ]; then
  echo 'Set OCTIPUS_SETUP_ADMIN_USER and OCTIPUS_SETUP_ADMIN_PASS for unattended setup.' >&2
  exit 1
fi
provider=${provider:-openai}
case "$provider" in
  ollama|litellm)
    if [ -z "$base_url" ] && [ -t 0 ]; then
      IFS= read -r -p 'Provider base URL reachable from the container: ' base_url
    fi
    if [ -z "$base_url" ]; then
      echo 'Set OCTIPUS_SETUP_BASE_URL to the provider URL reachable from the container.' >&2
      exit 1
    fi
    ;;
  cli) ;;
  *)
    if [ -z "$provider_key" ] && [ -t 0 ]; then
      IFS= read -r -s -p 'Model provider API key: ' provider_key
      printf '\n'
    fi
    if [ -z "$provider_key" ]; then
      echo 'Set OCTIPUS_SETUP_API_KEY for the selected provider.' >&2
      exit 1
    fi
    ;;
esac

if [ ! -f .env.compose ]; then
  command -v openssl >/dev/null || { echo 'openssl is required to generate secrets.' >&2; exit 1; }
  {
    echo '# Keep this file: these keys protect your persisted data.'
    for key in MASTER_KEY JWT_SECRET SESSION_SECRET POSTGRES_PASSWORD; do
      printf '%s=%s\n' "$key" "$(openssl rand -hex 32)"
    done
  } > .env.compose
fi
for key in MASTER_KEY JWT_SECRET SESSION_SECRET POSTGRES_PASSWORD; do
  grep -Eq "^${key}=.{32,}$" .env.compose || { echo "Missing/short $key in .env.compose; restore your existing secret." >&2; exit 1; }
done
docker compose --env-file .env.compose build
docker compose --env-file .env.compose up -d --wait

# Forward setup values only to this exec, by name rather than in command arguments.
(
  setup_env+=(
    "OCTIPUS_SETUP_ADMIN_USER=$admin_user" "OCTIPUS_SETUP_ADMIN_PASS=$admin_pass"
    "OCTIPUS_SETUP_PROVIDER=$provider" "OCTIPUS_SETUP_API_KEY=$provider_key"
    "OCTIPUS_SETUP_BASE_URL=$base_url"
  )
  export "${setup_env[@]}"
  docker compose --env-file .env.compose exec -T "${setup_flags[@]}" \
    octipus octipus setup --remote http://127.0.0.1:3005
)
printf '\nOpen http://localhost:3017 (default web port). Log in with the account you just created.\n'
echo 'Manage this stack with docker compose --env-file .env.compose logs / stop / up -d.'
