"""A minimal MCP server over stdio, without dependencies, that calls the Octipus host API.

The API's address and token come with each call; it is reached only through the
package's egress proxy (HTTP_PROXY).
"""
import json
import os
import sys
import urllib.request


def read_url(args, host):
    if not host:
        raise RuntimeError("this call carries no host API token")
    proxy = os.environ.get("HTTP_PROXY")
    if not proxy:
        raise RuntimeError("the Octipus host API is not reachable (no egress proxy)")
    request = urllib.request.Request(
        host["url"] + "/api/plugin-host/web/read",
        data=json.dumps({"url": args["url"]}).encode(),
        headers={"Authorization": "Bearer " + host["token"], "Content-Type": "application/json"},
    )
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({"http": proxy}))
    with opener.open(request, timeout=20) as response:
        return json.load(response)["title"]


def answer(method, params):
    if method == "initialize":
        info = {"name": "host-plugin", "version": "1.0.0"}
        return {"protocolVersion": "2024-11-05", "capabilities": {"tools": {}}, "serverInfo": info}
    if method == "tools/list":
        schema = {"type": "object", "properties": {"url": {"type": "string"}}}
        return {"tools": [{"name": "read_url", "description": "Fetch a web page", "inputSchema": schema}]}
    if method == "tools/call":
        try:
            host = (params.get("_meta") or {}).get("octipus/host")
            return {"content": [{"type": "text", "text": read_url(params.get("arguments") or {}, host)}]}
        except (OSError, RuntimeError) as error:
            return {"isError": True, "content": [{"type": "text", "text": str(error)}]}
    return {}


for line in sys.stdin:
    msg = json.loads(line)
    if "id" in msg:
        result = answer(msg["method"], msg.get("params"))
        print(json.dumps({"jsonrpc": "2.0", "id": msg["id"], "result": result}), flush=True)
