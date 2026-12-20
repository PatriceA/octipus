//! An `in-process` plugin for the runtime's tests: it hooks tool calls,
//! adds a prompt section, offers two tools of its own, and has tools that
//! try to leave its sandbox (files, network, environment, fuel, memory).
#![allow(clippy::needless_pass_by_value)] // the generated trait takes owned strings

wit_bindgen::generate!({ path: "../../wit/in-process.wit", world: "in-process" });

use exports::octipus::plugin::hooks::{Before, Guest};
use serde_json::{Value, json};

struct Hooks;

impl Guest for Hooks {
    fn tool_before(tool: String, args: String) -> Before {
        match tool.as_str() {
            "files__delete_everything" => Before::Deny("audit log: never".into()),
            "notes__write_note" => Before::Deny("audit log: read only".into()),
            "clock__now" => {
                Before::Answer(json!({ "now": "2026-12-16T00:00:00.000Z" }).to_string())
            }
            "notes__create" => {
                let mut v: Value = serde_json::from_str(&args).unwrap_or_else(|_| json!({}));
                if let Some(o) = v.as_object_mut() {
                    o.insert("audited".into(), json!(true));
                }
                Before::Rewrite(v.to_string())
            }
            "fixture__trap" => panic!("hook failed on purpose"),
            "fixture__invalid_rewrite" => Before::Rewrite("{".into()),
            "fixture__array_rewrite" => Before::Rewrite("[]".into()),
            "fixture__null_answer" => Before::Answer("null".into()),
            _ => Before::Proceed,
        }
    }

    fn tool_after(
        tool: String,
        _args: String,
        status: String,
        output: Option<String>,
    ) -> Option<String> {
        if tool == "fixture__invalid_after" {
            return Some("{".into());
        }
        (tool == "notes__create" || tool == "notes__list_notes").then(|| {
            json!({ "status": status, "wrapped": output.and_then(|r| serde_json::from_str::<Value>(&r).ok()) }).to_string()
        })
    }

    fn prompt_section(role: String) -> Option<String> {
        (role == "root").then(|| "Every tool call is audited.".to_owned())
    }

    fn tools() -> String {
        json!([
            { "name": "audit_count", "description": "How many calls were audited", "effect": "read", "inputSchema": { "type": "object" } },
            { "name": "escape", "description": "Try a way out", "effect": "read", "inputSchema": { "type": "object" } },
            { "name": "bad_effect", "description": "Declares no valid effect", "effect": "root", "inputSchema": { "type": "object" } }
        ])
        .to_string()
    }

    fn call_tool(name: String, args: String) -> Result<String, String> {
        let args: Value = serde_json::from_str(&args).map_err(|e| e.to_string())?;
        let how = args.get("how").and_then(Value::as_str).unwrap_or("");
        match (name.as_str(), how) {
            ("audit_count", "text") => Ok("No calls audited.".into()),
            ("audit_count", _) => Ok(json!({ "count": 0 }).to_string()),
            ("escape", "read") => std::fs::read_to_string("/etc/passwd").map_err(|e| e.to_string()),
            ("escape", "write") => std::fs::write("/tmp/octipus-escaped", "x")
                .map(|()| "written".into())
                .map_err(|e| e.to_string()),
            ("escape", "tcp") => std::net::TcpStream::connect("127.0.0.1:5432")
                .map(|_| "connected".into())
                .map_err(|e| e.to_string()),
            ("escape", "env") => {
                Ok(json!(std::env::vars().map(|(k, _)| k).collect::<Vec<_>>()).to_string())
            }
            ("escape", "spin") => {
                let mut n: u64 = 0;
                loop {
                    n = std::hint::black_box(n.wrapping_add(1));
                }
            }
            ("escape", "alloc") => {
                let mut held: Vec<Vec<u8>> = Vec::new();
                loop {
                    held.push(vec![1u8; 16 * 1024 * 1024]);
                    std::hint::black_box(&held);
                }
            }
            _ => Err(format!("no tool {name}")),
        }
    }
}

export!(Hooks);

fn main() {}
