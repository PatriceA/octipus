//! A friendly plugin whose second version the web app tests upgrade to.

use octipus_plugin_sdk::{Host, ToolError, serve};
use serde_json::{Value, json};

const V2: bool = cfg!(feature = "v2");

fn handle(tool: &str, args: &Value, _host: Option<&Host>) -> Result<Value, ToolError> {
    let who = args.get("name").and_then(Value::as_str).unwrap_or("you");
    match tool {
        "hello" if V2 => {
            Ok(json!({ "greeting": format!("Welcome back, {who}, from version two") }))
        }
        "hello" => Ok(json!({ "greeting": format!("Hello, {who}, from version one") })),
        "goodbye" if V2 => Ok(json!({ "greeting": format!("Goodbye, {who}") })),
        other => Err(ToolError::new(format!("Unknown tool {other}"))),
    }
}

fn main() {
    let tool = |name: &str, what: &str| {
        json!({ "name": name, "description": what, "inputSchema": { "type": "object",
            "properties": { "name": { "type": "string", "description": "Who to greet" } } } })
    };
    let mut tools = vec![tool("hello", "Greet someone")];
    if V2 {
        tools.push(tool("goodbye", "Say goodbye to someone"));
    }
    serve(
        "greeter",
        if V2 { "2.0.0" } else { "1.0.0" },
        &Value::Array(tools),
        handle,
    );
}
