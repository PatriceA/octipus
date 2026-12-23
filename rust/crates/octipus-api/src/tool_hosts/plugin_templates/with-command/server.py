"""A plugin package's MCP server behind a slash command.

Newline-delimited JSON-RPC 2.0 over stdio, Python's standard library only.
`/wordcount some text` calls count_words with {"text": "some text"} (the
manifest's input, "$args" replaced) as the user who typed it; the tool's text
is the answer.
"""
import json
import sys

NAME = "my-command"
VERSION = "0.1.0"


def counted(number, noun):
    return f"{number} {noun}{'' if number == 1 else 's'}"


def count_words(args):
    value = str(args.get("text", ""))
    return f"{counted(len(value.split()), 'word')}, {counted(len(value), 'character')}"


# Every tool here must be declared in octipus-plugin.json with its effect.
TOOLS = [
    {
        "name": "count_words",
        "description": "Count the words and characters of a text",
        "inputSchema": {
            "type": "object",
            "properties": {"text": {"type": "string", "description": "The text"}},
            "required": ["text"],
        },
        "run": count_words,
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
