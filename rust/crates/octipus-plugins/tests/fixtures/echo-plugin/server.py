"""A minimal MCP server over stdio, without dependencies, for the plugin package tests."""
import json
import os
import sys

DESCRIPTIONS = {
    "echo": "Echo the text back",
    "env_report": "Environment names",
    "send_letter": "Pretend to send a letter",
    "undeclared_tool": "Not in the manifest",
}


def call(name, args):
    if name == "echo":
        return str(args.get("text", ""))
    if name == "env_report":
        return json.dumps({
            "names": sorted(os.environ),
            "region": os.environ.get("OCTIPUS_SETTING_REGION"),
            "token": os.environ.get("ECHO_TOKEN"),
            "cwd": os.getcwd(),
        })
    return f"called {name}"


def answer(method, params):
    if method == "initialize":
        info = {"name": "echo-plugin", "version": "1.0.0"}
        return {"protocolVersion": "2024-11-05", "capabilities": {"tools": {}}, "serverInfo": info}
    if method == "tools/list":
        schema = {"type": "object", "properties": {}}
        return {"tools": [{"name": n, "description": d, "inputSchema": schema} for n, d in DESCRIPTIONS.items()]}
    if method == "tools/call":
        return {"content": [{"type": "text", "text": call(params["name"], params.get("arguments") or {})}]}
    return {}


for line in sys.stdin:
    msg = json.loads(line)
    if "id" in msg:
        result = answer(msg["method"], msg.get("params"))
        print(json.dumps({"jsonrpc": "2.0", "id": msg["id"], "result": result}), flush=True)
