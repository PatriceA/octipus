"""A plugin that uses a vault-backed connection of Octipus; see host_client.py."""
import json
import os

from host_client import host_call, serve_plugin


def connection_check(_args, meta):
    connection = os.environ.get("OCTIPUS_SETTING_CONNECTION")
    path = os.environ.get("OCTIPUS_SETTING_HEALTH_PATH")
    if not connection or not path:
        message = "Choose a service connection and its health endpoint in plugin setup."
        return {"ok": False, "message": message}
    request = {"connection": connection, "path": path}
    result = host_call(meta, "connections:read", "POST", "/connections/get", request)
    if result.get("ok") is True:
        return {"ok": True, "message": "The service connection is working."}
    return {"ok": False, "message": f"The service returned HTTP {result.get('status')}."}


if __name__ == "__main__":
    here = os.path.dirname(os.path.abspath(__file__))
    with open(os.path.join(here, "octipus-plugin.json"), encoding="utf-8") as file:
        manifest = json.load(file)
    serve_plugin(manifest, {"connection_check": {"run": connection_check}})
