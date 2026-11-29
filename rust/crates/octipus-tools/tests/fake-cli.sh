#!/usr/bin/env bash
# Fake vendor CLI for cli_agent_parity.rs (installed as claude, codex and agy).
# Records its argv, cwd, chosen environment and stdin under $FAKE_CLI_OUT and
# replays $FAKE_CLI_SCRIPT line by line. Directives:
#   @read          read one stdin line (recorded)     @stderr <text>  to stderr
#   @raw <text>    print without a newline            @exit <code>    drain stdin, exit
#   @hang          sleep until killed                 __CWD__         replaced by $PWD
out="$FAKE_CLI_OUT"
printf '%s\n' "$PWD" > "$out/cwd"
for a in "$@"; do printf '%s\0' "$a"; done > "$out/argv"
env | grep -E '^(HOME|USERPROFILE|XDG_CONFIG_HOME|ANTIGRAVITY_GEMINI_DIR|AGY_CLI_DISABLE_AUTO_UPDATE|OCTIPUS_AGENT_URL|OCTIPUS_AGENT_KEY|MCP_TOOL_TIMEOUT)=' | sort > "$out/env"
: > "$out/stdin"
while IFS= read -r line <&3 || [ -n "$line" ]; do
  case "$line" in
    '@read') IFS= read -r input; printf '%s\n' "$input" >> "$out/stdin" ;;
    '@stderr '*) printf '%s\n' "${line#@stderr }" >&2 ;;
    '@raw '*) printf '%s' "${line#@raw }" ;;
    '@exit '*) cat >> "$out/stdin"; exit "${line#@exit }" ;;
    '@hang') exec sleep 600 ;;
    *) printf '%s\n' "${line//__CWD__/$PWD}" ;;
  esac
done 3< "$FAKE_CLI_SCRIPT"
cat >> "$out/stdin"
