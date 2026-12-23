"""A plugin package's MCP server with a schedule.

Newline-delimited JSON-RPC 2.0 over stdio, Python's standard library only. The
cron runner calls `check` with the schedule's input; it runs as the admin who
installed the package, unattended, so a read tool runs, a write tool needs that
admin's ALLOW rule and an external one never runs. Keep state in
OCTIPUS_PLUGIN_DATA_DIR.
"""
import json
import os
import sys
from datetime import datetime, timezone

NAME = "my-schedule"
VERSION = "0.1.0"


def log_file():
    folder = os.environ.get("OCTIPUS_PLUGIN_DATA_DIR")
    if not folder:
        raise RuntimeError("OCTIPUS_PLUGIN_DATA_DIR is not set")
    os.makedirs(folder, exist_ok=True)
    return os.path.join(folder, "checks.jsonl")


def check(args):
    # Replace with the real check (an API call through the declared hosts, say).
    entry = {
        "at": datetime.now(timezone.utc).isoformat(),
        "source": str(args.get("source", "agent")),
        "ok": True,
    }
    with open(log_file(), "a", encoding="utf-8") as file:
        file.write(json.dumps(entry) + "\n")
    return f"checked at {entry['at']}"


def last_checks(args):
    try:
        with open(log_file(), encoding="utf-8") as file:
            lines = file.read().splitlines()
    except FileNotFoundError:
        return "no checks yet"
    limit = max(1, min(50, int(args.get("limit") or 5)))
    return "\n".join(lines[-limit:])


# Every tool here must be declared in octipus-plugin.json with its effect.
TOOLS = [
    {
        "name": "check",
        "description": "Run the periodic check and record when it ran",
        "inputSchema": {
            "type": "object",
            "properties": {
                "source": {"type": "string", "description": "Who asked: schedule or agent"}
            },
        },
        "run": check,
    },
    {
        "name": "last_checks",
        "description": "The most recent checks",
        "inputSchema": {
            "type": "object",
            "properties": {"limit": {"type": "number", "description": "How many (default 5)"}},
        },
        "run": last_checks,
    },
]


def text(value, is_error=False):
    result = {"content": [{"type": "text", "text": value}]}
    if is_error:
        result["isError"] = True
    return result


class MethodNotFound(Exception):
    pass


def handle(method, params):
    if method == "initialize":
        return {
            "protocolVersion": params.get("protocolVersion", "2024-11-05"),
            "capabilities": {"tools": {}},
            "serverInfo": {"name": NAME, "version": VERSION},
        }
    if method in ("ping", "shutdown"):  # shutdown: sent before Octipus stops the server
        return {}
    if method == "tools/list":
        return {"tools": [{k: v for k, v in tool.items() if k != "run"} for tool in TOOLS]}
    if method == "tools/call":
        name = params.get("name")
        tool = next((t for t in TOOLS if t["name"] == name), None)
        if tool is None:
            return text(f"Unknown tool: {name}", True)
        try:
            return text(str(tool["run"](params.get("arguments") or {})))
        except Exception as err:  # A tool error is a result with isError, so the agent sees why.
            return text(str(err), True)
    raise MethodNotFound(f"Method not found: {method}")


def send(message):
    # JSON escapes everything beyond ASCII, so the host's locale does not matter.
    print(json.dumps({"jsonrpc": "2.0", **message}), flush=True)


def answer(msg):
    try:
        send({"id": msg["id"], "result": handle(msg.get("method"), msg.get("params") or {})})
    except MethodNotFound as err:
        send({"id": msg["id"], "error": {"code": -32601, "message": str(err)}})
    except Exception as err:
        send({"id": msg["id"], "error": {"code": -32603, "message": str(err)}})


def main():
    for line in sys.stdin.buffer:
        try:
            msg = json.loads(line)
        except ValueError:
            send({"id": None, "error": {"code": -32700, "message": "Parse error"}})
            continue
        # Notifications (no id), such as notifications/initialized, get no answer.
        if isinstance(msg, dict) and msg.get("id") is not None:
            answer(msg)


if __name__ == "__main__":
    main()
