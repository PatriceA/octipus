"""A plugin package's MCP server that keeps per-user data in the store.

Newline-delimited JSON-RPC 2.0 over stdio, Python's standard library only.

OCTIPUS_PLUGIN_DATA_DIR is shared by every user of the install: never keep a
user's data there. The store is kept by Octipus for each user apart: a call's
token (in `_meta["octipus/host"]`) names the user who asked, and the store
answers for that user only. Reach it through the egress proxy (HTTP_PROXY), at
`<url>/api/plugin-host/store/<key>`, with `Authorization: Bearer <token>`.
"""
import http.client
import json
import os
import re
import sys
import threading
from datetime import datetime, timezone
from urllib.parse import urlsplit

NAME = "my-store"
VERSION = "0.1.0"


def host_request(host, method, path, body=None):
    """One JSON request to the host API, as an HTTP proxy expects it: with the full URL."""
    proxy = os.environ.get("HTTP_PROXY") or os.environ.get("http_proxy")
    if not proxy:
        raise RuntimeError(
            "The Octipus host API is not reachable (no egress proxy); "
            "is the plugin enabled with its host scopes approved?"
        )
    address = urlsplit(proxy)
    headers = {"Authorization": f"Bearer {host['token']}"}
    payload = None
    if body is not None:
        payload = json.dumps(body).encode()
        headers["Content-Type"] = "application/json"
    connection = http.client.HTTPConnection(address.hostname, address.port or 80, timeout=30)
    try:
        connection.request(method, f"{host['url']}/api/plugin-host{path}", payload, headers)
        response = connection.getresponse()
        status, raw = response.status, response.read()
    except (OSError, http.client.HTTPException) as err:
        raise RuntimeError(f"The Octipus host API could not be reached: {err}") from err
    finally:
        connection.close()
    try:
        return status, json.loads(raw)
    except ValueError:
        return status, {}


def store(host, scope, method, path, body=None):
    """A store request with the call's token; the answer, or None for a missing key."""
    if not host:
        raise RuntimeError(
            "This call carries no host API token: the plugin's host scopes are not approved, "
            "or it was not started by a user"
        )
    if scope not in host.get("scopes", []):
        raise RuntimeError(f"This call may not use {scope}")
    status, answer = host_request(host, method, path, body)
    if status == 404:
        return None
    if not 200 <= status < 300:
        raise RuntimeError(answer.get("error") or f"The host API answered {status}")
    return answer


def key_of(name):
    """A store key: letters, digits and . _ : / - (no empty, "." or ".." segment)."""
    return "memo/" + (re.sub(r"[^A-Za-z0-9._:-]", "-", str(name))[:100] or "note")


def remember(args, host):
    value = {"text": str(args.get("text", "")), "at": datetime.now(timezone.utc).isoformat()}
    path = f"/store/{key_of(args.get('name', 'note'))}"
    answer = store(host, "store:write", "PUT", path, {"value": value})
    if answer is None:
        raise RuntimeError("The host API has no store for this plugin")
    return f"remembered (version {answer['version']})"


def recall(args, host):
    if args.get("name") is None:
        answer = store(host, "store:read", "GET", "/store?prefix=memo/") or {"keys": []}
        names = [entry["key"][len("memo/") :] for entry in answer["keys"]]
        return ", ".join(names) or "nothing remembered yet"
    entry = store(host, "store:read", "GET", f"/store/{key_of(args['name'])}")
    return entry["value"]["text"] if entry else f"nothing remembered under {args['name']}"


# Every tool here must be declared in octipus-plugin.json with its effect;
# one that is not is hidden from agents and refused. A read tool's token never
# carries store:write.
TOOLS = [
    {
        "name": "remember",
        "description": "Remember a short text for the user who asks, under a name",
        "inputSchema": {
            "type": "object",
            "properties": {
                "name": {"type": "string", "description": "What to call it (default: note)"},
                "text": {"type": "string", "description": "The text"},
            },
            "required": ["text"],
        },
        "run": remember,
    },
    {
        "name": "recall",
        "description": "Recall what the user who asks remembered under a name, or list the names",
        "inputSchema": {
            "type": "object",
            "properties": {
                "name": {"type": "string", "description": "The name; leave it out to list them"}
            },
        },
        "run": recall,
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
        # The host API token of this one call: it names the user who asked, and dies with the call.
        host = (params.get("_meta") or {}).get("octipus/host")
        try:
            return text(str(tool["run"](params.get("arguments") or {}, host)))
        except Exception as err:  # A tool error is a result with isError, so the agent sees why.
            return text(str(err), True)
    raise MethodNotFound(f"Method not found: {method}")


output = threading.Lock()


def send(message):
    # JSON escapes everything beyond ASCII, so the host's locale does not matter.
    with output:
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
            # A thread for each call: one that waits for the host holds up no other.
            threading.Thread(target=answer, args=(msg,)).start()


if __name__ == "__main__":
    main()
