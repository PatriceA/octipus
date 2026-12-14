//! {{project-name}}: an Octipus plugin (runtime `wasm`). Build with
//! `octipus plugin pack`, check with `octipus plugin test`.

use octipus_plugin_sdk::{Host, ToolError, serve};
use serde_json::{Value, json};

fn handle(tool: &str, args: &Value, _host: Option<&Host>) -> Result<Value, ToolError> {
    match tool {
        "hello" => {
            let who = args.get("name").and_then(Value::as_str).unwrap_or("world");
            Ok(json!({ "greeting": format!("Hello, {who}!") }))
        }
        other => Err(ToolError::new(format!("Unknown tool {other}"))),
    }
}

fn main() {
    let tools = json!([{
        "name": "hello",
        "description": "Say hello",
        "inputSchema": {
            "type": "object",
            "properties": { "name": { "type": "string", "description": "Who to greet" } },
        },
    }]);
    serve("{{project-name}}", env!("CARGO_PKG_VERSION"), &tools, handle);
}
