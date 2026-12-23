"""A plugin package's MCP server: newline-delimited JSON-RPC 2.0 over stdio.

Python's standard library only. Octipus starts it in the package directory
(read-only under the sandbox) and calls initialize, tools/list and tools/call.
Keep the plugin's own state in OCTIPUS_PLUGIN_DATA_DIR, the only writable
directory. It is shared by every user of the install: never keep a user's data
there; per-user data goes in the store (see the with-store template).
"""
import json
import os
import sys
from datetime import datetime, timezone

NAME = "my-tools"
VERSION = "0.1.0"


def greet(args):
    greeting = os.environ.get("OCTIPUS_SETTING_GREETING") or "Hello"
    return f"{greeting}, {args.get('name', 'there')}!"


def save_note(args):
    folder = os.environ.get("OCTIPUS_PLUGIN_DATA_DIR")
    if not folder:
        raise RuntimeError("OCTIPUS_PLUGIN_DATA_DIR is not set")
    os.makedirs(folder, exist_ok=True)
    note = {"at": datetime.now(timezone.utc).isoformat(), "text": str(args.get("text", ""))}
    with open(os.path.join(folder, "notes.jsonl"), "a", encoding="utf-8") as file:
        file.write(json.dumps(note) + "\n")
    return "saved"


# Every tool here must be declared in octipus-plugin.json with its effect;
# one that is not is hidden from agents and refused.
TOOLS = [
    {
        "name": "greet",
        "description": "Greet someone by name",
        "inputSchema": {
            "type": "object",
            "properties": {"name": {"type": "string", "description": "Who to greet"}},
            "required": ["name"],
        },
        "run": greet,
    },
    {
        "name": "save_note",
        "description": "Keep a short note in the plugin's data directory",
        "inputSchema": {
            "type": "object",
            "properties": {"text": {"type": "string", "description": "The note"}},
            "required": ["text"],
        },
        "run": save_note,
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
