"""Vendored host client, Python's standard library only. Credentials remain in Octipus."""
import http.client
import json
import os
import sys
import threading
from urllib.parse import urlsplit

HOST = "http://octipus-host.internal"
MAX_RESPONSE = 8 * 1024 * 1024
NO_INPUT = {"type": "object", "properties": {}, "additionalProperties": False}

output = threading.Lock()


def host_call(meta, scope, method, path, body=None, allow_404=False):
    """One JSON request to the host API with the call's token."""
    if not meta or scope not in meta.get("scopes", []):
        raise RuntimeError(f"This call does not have {scope}. Check the plugin's approved access.")
    target = urlsplit(meta["url"])
    if f"{target.scheme}://{target.netloc}" != HOST or not path.startswith("/") or path.startswith("//"):
        raise RuntimeError("Invalid host API destination.")
    proxy = urlsplit(os.environ.get("HTTP_PROXY") or os.environ.get("http_proxy") or "")
    if not proxy.hostname:
        raise RuntimeError("The Octipus host API is not reachable (no egress proxy).")
    headers = {"Authorization": f"Bearer {meta['token']}"}
    payload = None
    if body is not None:
        payload = json.dumps(body).encode()
        headers["Content-Type"] = "application/json"
    connection = http.client.HTTPConnection(proxy.hostname, proxy.port or 80, timeout=30)
    try:
        # An HTTP proxy expects the full URL.
        connection.request(method, f"{HOST}/api/plugin-host{path}", payload, headers)
        response = connection.getresponse()
        status, raw = response.status, response.read(MAX_RESPONSE + 1)
    except TimeoutError as err:
        raise RuntimeError("Host request timed out.") from err
    finally:
        connection.close()
    if len(raw) > MAX_RESPONSE:
        raise RuntimeError("Host response exceeded 8 MB.")
    try:
        value = json.loads(raw)
    except ValueError as err:
        raise RuntimeError("Host returned an invalid JSON response.") from err
    if allow_404 and status == 404:
        return None
    if not 200 <= status < 300:
        raise RuntimeError(value.get("error") or f"Host request failed ({status}).")
    return value


def serve_plugin(manifest, handlers):
    """Serve the declared handlers; input validation stays in each handler.

    A handler is {"run": function(arguments, meta), "inputSchema"?: schema}; what
    run returns is sent as JSON text.
    """

    def send(message):
        with output:
            print(json.dumps({"jsonrpc": "2.0", **message}), flush=True)

    def call(params):
        name = params.get("name")
        if name not in manifest["tools"] or name not in handlers:
            raise RuntimeError("Unknown tool.")
        meta = (params.get("_meta") or {}).get("octipus/host")
        return handlers[name]["run"](params.get("arguments") or {}, meta)

    def answer(message):
        request, method = message["id"], message.get("method")
        if method == "initialize":
            info = {"name": manifest["name"], "version": manifest["version"]}
            result = {"protocolVersion": "2024-11-05", "capabilities": {"tools": {}}, "serverInfo": info}
        elif method in ("ping", "shutdown"):  # shutdown: sent before Octipus stops the server
            result = {}
        elif method == "tools/list":
            result = {
                "tools": [
                    {
                        "name": name,
                        "description": tool["description"],
                        "inputSchema": handlers.get(name, {}).get("inputSchema", NO_INPUT),
                    }
                    for name, tool in manifest["tools"].items()
                ]
            }
        elif method == "tools/call":
            try:
                value = json.dumps(call(message.get("params") or {}))
                result = {"content": [{"type": "text", "text": value}]}
            except Exception as err:  # The agent sees why the tool failed.
                result = {"isError": True, "content": [{"type": "text", "text": str(err)}]}
        else:
            send({"id": request, "error": {"code": -32601, "message": "Method not found"}})
            return
        send({"id": request, "result": result})

    for line in sys.stdin.buffer:
        try:
            message = json.loads(line)
        except ValueError:
            print("Ignoring malformed JSON-RPC input.", file=sys.stderr)
            continue
        # Notifications (no id) get no answer.
        if isinstance(message, dict) and message.get("id") is not None:
            # A thread for each call: one that waits for the host holds up no other.
            threading.Thread(target=answer, args=(message,)).start()
