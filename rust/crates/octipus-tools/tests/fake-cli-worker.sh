#!/usr/bin/env bash
# Fake vendor CLI for cli_agent_worker_parity.rs, installed (symlinked) as
# <root>/bin/claude and <root>/bin/codex. The worker's environment is an
# allowlist, so the scenario lives beside the binary: spawn N replays
# <root>/spawns/N.txt and records argv, cwd, chosen environment and stdin under
# <root>/out/N/. `codex mcp list --json` prints <root>/codex-mcp.json and does
# not count as a spawn. Directives:
#   @read            read one stdin line (recorded)
#   @ack-interrupt   read one line, answer its control_request with success
#   @ack-user        read one line, echo its user message uuid back
#   @stderr <text>   to stderr              @exit <code>  drain stdin, exit
#   @hang            sleep until killed     __CWD__       replaced by $PWD
#   @quit <code>     exit without draining stdin (the worker may keep it open)
#   @burst <count>   emit the next count protocol lines in one stdout write
#   @wait <name>     wait until <root>/<name> exists (the test's actions are done)
root="$(cd "$(dirname "$0")/.." && pwd)"
if [ "$1 $2 $3" = "mcp list --json" ]; then cat "$root/codex-mcp.json"; exit 0; fi
n=$(( $(cat "$root/count" 2>/dev/null || echo 0) + 1 ))
echo "$n" > "$root/count"
out="$root/out/$n"
mkdir -p "$out"
printf '%s\n' "$PWD" > "$out/cwd"
for a in "$@"; do printf '%s\0' "$a"; done > "$out/argv"
env | grep -E '^(HOME|PATH|TMPDIR|TMP|TEMP|OCTIPUS_AGENT_URL|OCTIPUS_AGENT_KEY|npm_config_store_dir|CLAUDE_CONFIG_DIR|XDG_CONFIG_HOME|CLAUDECODE|MCP_TOOL_TIMEOUT|CODEX_HOME|GH_CONFIG_DIR|GIT_[A-Z0-9_]+)=' | sort > "$out/env"
: > "$out/stdin"
field() { printf '%s' "$1" | sed -n "s/.*\"$2\":\"\\([^\"]*\\)\".*/\\1/p"; }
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
    *) printf '%s\n' "${line//__CWD__/$PWD}" ;;
  esac
done 3< "$root/spawns/$n.txt"
cat >> "$out/stdin"
