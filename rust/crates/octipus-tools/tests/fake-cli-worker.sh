#!/usr/bin/env bash
# Fake vendor CLI for cli_agent_worker_parity.rs, installed (symlinked) as
# <root>/bin/{claude,codex,grok,vibe,muse}. The worker's environment is an
# allowlist, so the scenario lives beside the binary: spawn N replays
# <root>/spawns/N.txt and records argv, cwd, chosen environment and stdin under
# <root>/out/N/. `codex mcp list --json` prints <root>/codex-mcp.json and does
# not count as a spawn, nor does `muse skills list --json` (one user skill).
# A muse run's settings.json and a vibe run's config.toml are copied to
# <root>/out/N/ as launched. Directives:
#   @read            read one stdin line (recorded)
#   @ack-interrupt   read one line, answer its control_request with success
#   @ack-user        read one line, echo its user message uuid back
#   @stderr <text>   to stderr              @exit <code>  drain stdin, exit
#   @hang            sleep until killed     __CWD__       replaced by $PWD
#   @quit <code>     exit without draining stdin (the worker may keep it open)
#   @burst <count>   emit the next count protocol lines in one stdout write
#   @wait <name>     wait until <root>/<name> exists (the test's actions are done)
#   @muse-log        write muse's session log for the stdin's sessionId
#   __MSG__          replaced by the last clientUserMessageId on stdin (Codex)
#   __UUID__         replaced by the uuid of the last user message on stdin
#   __SID__          replaced by the first sessionId the worker sent on stdin
root="$(cd "$(dirname "$0")/.." && pwd)"
if [ "$1 $2 $3" = "mcp list --json" ]; then cat "$root/codex-mcp.json"; exit 0; fi
if [ "$1 $2 $3" = "skills list --json" ]; then
  printf '%s\n' '{"skills":[{"scope":"user","path":"/s/a","activation":"auto"},{"scope":"bundled","path":"/s/b","activation":"off"}]}'; exit 0
fi
n=$(( $(cat "$root/count" 2>/dev/null || echo 0) + 1 ))
echo "$n" > "$root/count"
out="$root/out/$n"
mkdir -p "$out"
printf '%s\n' "$PWD" > "$out/cwd"
for a in "$@"; do printf '%s\0' "$a"; done > "$out/argv"
env | grep -E '^(HOME|PATH|TMPDIR|TMP|TEMP|OCTIPUS_AGENT_URL|OCTIPUS_AGENT_KEY|npm_config_store_dir|CLAUDE_CONFIG_DIR|XDG_CONFIG_HOME|XDG_DATA_HOME|CLAUDECODE|MCP_TOOL_TIMEOUT|CODEX_HOME|GH_CONFIG_DIR|VIBE_HOME|GROK_[A-Z_]+|GIT_[A-Z0-9_]+)=' | sort > "$out/env"
[ -f "$XDG_CONFIG_HOME/muse/settings.json" ] && cp "$XDG_CONFIG_HOME/muse/settings.json" "$out/muse-settings"
[ -n "$VIBE_HOME" ] && [ -f "$VIBE_HOME/config.toml" ] && cp "$VIBE_HOME/config.toml" "$out/vibe-config"
: > "$out/stdin"
field() { printf '%s' "$1" | sed -n "s/.*\"$2\":\"\\([^\"]*\\)\".*/\\1/p"; }
msg() { grep -o '"clientUserMessageId":"[^"]*"' "$out/stdin" | tail -1 | cut -d'"' -f4; }
uid() { grep -o '"uuid":"[^"]*"' "$out/stdin" | tail -1 | cut -d'"' -f4; }
sid() { grep -o '"sessionId":"[^"]*"' "$out/stdin" | head -1 | cut -d'"' -f4; }
while IFS= read -r line <&3 || [ -n "$line" ]; do
  case "$line" in
    '@burst '*) burst=''
      for ((i=0; i<${line#@burst }; i++)); do
        IFS= read -r item <&3
        burst+="${item//__CWD__/$PWD}"$'\n'
      done
      printf '%s' "$burst" ;;
    '@read') IFS= read -r input; printf '%s\n' "$input" >> "$out/stdin" ;;
    '@ack-interrupt') IFS= read -r input; printf '%s\n' "$input" >> "$out/stdin"
      printf '{"type":"control_response","response":{"subtype":"success","request_id":"%s"}}\n' "$(field "$input" request_id)" ;;
    '@ack-user') IFS= read -r input; printf '%s\n' "$input" >> "$out/stdin"
      printf '{"type":"user","uuid":"%s","message":{"role":"user","content":"ack"}}\n' "$(field "$input" uuid)" ;;
    '@stderr '*) printf '%s\n' "${line#@stderr }" >&2 ;;
    '@exit '*) cat >> "$out/stdin"; exit "${line#@exit }" ;;
    '@hang') exec sleep 600 ;;
    '@quit '*) exit "${line#@quit }" ;;
    '@wait '*) while [ ! -e "$root/${line#@wait }" ]; do sleep 0.02; done ;;
    '@muse-log') log="${XDG_DATA_HOME:-$HOME/.local/share}/muse/sessions/2026/01/01/$(sid)"
      mkdir -p "$log"; : > "$log/session.jsonl" ;;
    *) line="${line//__CWD__/$PWD}"; [[ "$line" == *__MSG__* ]] && line="${line//__MSG__/$(msg)}"; [[ "$line" == *__UUID__* ]] && line="${line//__UUID__/$(uid)}"; printf '%s\n' "${line//__SID__/$(sid)}" ;;
  esac
done 3< "$root/spawns/$n.txt"
cat >> "$out/stdin"
