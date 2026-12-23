"""A minimal MCP server over stdio for the contribution tests: it only lists its tools."""
import json
import sys

TOOLS = ["hello"]


def answer(method):
    if method == "initialize":
        info = {"name": "role-plugin", "version": "1.0.0"}
        return {"protocolVersion": "2024-11-05", "capabilities": {"tools": {}}, "serverInfo": info}
    if method == "tools/list":
        schema = {"type": "object", "properties": {}}
        return {"tools": [{"name": n, "description": n, "inputSchema": schema} for n in TOOLS]}
    return {}


for line in sys.stdin:
    msg = json.loads(line)
    if "id" in msg:
        print(json.dumps({"jsonrpc": "2.0", "id": msg["id"], "result": answer(msg["method"])}), flush=True)
