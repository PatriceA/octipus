//! SDK protocol boundaries, without transport or shared mutable fixtures.

use std::cell::Cell;
use std::time::Instant;

use octipus_plugin_sdk::{Host, ToolError, handle_line};
use serde_json::{Value, json};

fn echo(name: &str, args: &Value, host: Option<&Host>) -> Result<Value, ToolError> {
    if name != "echo" {
        return Err(ToolError::new(format!("Unknown tool {name}")));
    }
    assert!(host.is_none());
    Ok(args.clone())
}

#[test]
fn zero_and_string_ids_survive_round_trip() {
    for id in [json!(0), json!("request-α")] {
        let line = json!({"jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": {"name": "echo", "arguments": {"text": "line\n雪"}}});
        let reply = handle_line("edge", "1.0.0", &json!([]), &echo, &line.to_string()).unwrap();
        assert_eq!(reply["id"], id);
        assert_eq!(reply["jsonrpc"], "2.0");
        let result: Value =
            serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(result, line["params"]["arguments"]);
    }
}

#[test]
fn notifications_and_blank_lines_never_dispatch_tools() {
    let calls = Cell::new(0);
    let handler = |_: &str, _: &Value, _: Option<&Host>| {
        calls.set(calls.get() + 1);
        Ok(json!({}))
    };
    for line in [
        "",
        " \t\r\n",
        r#"{"method":"tools/call","params":{"name":"echo"}}"#,
        r#"{"id":null,"method":"tools/call","params":{"name":"echo"}}"#,
    ] {
        assert!(handle_line("edge", "1.0.0", &json!([]), &handler, line).is_none());
    }
    assert_eq!(calls.get(), 0);
}

#[test]
fn malformed_json_and_unknown_methods_return_protocol_errors_without_dispatch() {
    let handler = |_: &str, _: &Value, _: Option<&Host>| -> Result<Value, ToolError> {
        panic!("protocol error must not dispatch a tool")
    };
    for line in ["{", r#"{"id":1,"method":"ping",}"#] {
        let reply = handle_line("edge", "1.0.0", &json!([]), &handler, line).unwrap();
        assert_eq!(
            reply,
            json!({"jsonrpc":"2.0", "id":null,
            "error":{"code":-32700,"message":"Parse error"}})
        );
    }
    let reply = handle_line(
        "edge",
        "1.0.0",
        &json!([]),
        &handler,
        r#"{"id":0,"method":"unsupported"}"#,
    )
    .unwrap();
    assert_eq!(
        reply,
        json!({"jsonrpc":"2.0", "id":0,
        "error":{"code":-32601,"message":"Method not found: unsupported"}})
    );
}

#[test]
fn missing_and_null_arguments_become_empty_objects() {
    for params in [
        json!({"name":"echo"}),
        json!({"name":"echo","arguments":null}),
    ] {
        let line = json!({"id":1,"method":"tools/call","params":params});
        let reply = handle_line("edge", "1.0.0", &json!([]), &echo, &line.to_string()).unwrap();
        assert_eq!(reply["result"]["content"][0]["text"], "{}");
    }
}

#[test]
fn tool_refusals_remain_mcp_results_and_next_request_still_works() {
    let handler = |name: &str, args: &Value, host: Option<&Host>| {
        if name == "refuse" {
            Err(ToolError::new("fixture refusal\n雪"))
        } else {
            echo(name, args, host)
        }
    };
    let reply = handle_line(
        "edge",
        "1.0.0",
        &json!([]),
        &handler,
        r#"{"id":1,"method":"tools/call","params":{"name":"refuse"}}"#,
    )
    .unwrap();
    assert!(reply.get("error").is_none());
    assert_eq!(
        reply["result"],
        json!({"isError":true,
        "content":[{"type":"text","text":"fixture refusal\n雪"}]})
    );
    let reply = handle_line(
        "edge",
        "1.0.0",
        &json!([]),
        &handler,
        r#"{"id":2,"method":"tools/call","params":{"name":"echo","arguments":{"ok":true}}}"#,
    )
    .unwrap();
    assert_eq!(reply["id"], 2);
    assert!(reply["result"].get("isError").is_none());
    assert_eq!(reply["result"]["content"][0]["text"], r#"{"ok":true}"#);
}

#[test]
fn incomplete_host_metadata_never_supplies_a_grant() {
    for meta in [
        Value::Null,
        json!({}),
        json!({"octipus/host":null}),
        json!({"octipus/host":{"url":"http://127.0.0.1"}}),
        json!({"octipus/host":{"url":42,"scopes":["notes:write"]}}),
    ] {
        assert!(Host::from_meta(Some(&meta)).is_none());
        let line = json!({"id":1,"method":"tools/call","params":{
            "name":"echo","_meta":meta}});
        let reply = handle_line("edge", "1.0.0", &json!([]), &echo, &line.to_string()).unwrap();
        assert_eq!(reply["result"]["content"][0]["text"], "{}");
    }
}

#[test]
fn benchmark_protocol_dispatch_without_timing_threshold() {
    let start = Instant::now();
    for _ in 0..10_000 {
        let reply = handle_line(
            "edge",
            "1.0.0",
            &json!([]),
            &echo,
            r#"{"id":0,"method":"tools/call","params":{"name":"echo","arguments":{"ok":true}}}"#,
        )
        .unwrap();
        assert_eq!(reply["result"]["content"][0]["text"], r#"{"ok":true}"#);
    }
    eprintln!(
        "10000 SDK tool dispatches: {:?} (observational)",
        start.elapsed()
    );
}
