//! A `final` tool switches tools off only when it succeeded (tool-executor.ts).
#![allow(clippy::unwrap_used, clippy::expect_used)]
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use octipus_agent::{Agent, ChatModel, DEFAULT_TOOL_OUTPUT_SOFT_CAP, LoopConfig, Tool};
use octipus_models::{ClassifiedError, Completion, Request, ToolCall, ToolSpec, Usage};
use serde_json::{Value, json};

/// Pops scripted completions and records how many tools each request offered.
#[derive(Clone)]
struct Model(Arc<Mutex<VecDeque<Completion>>>, Arc<Mutex<Vec<usize>>>);

impl ChatModel for Model {
    fn complete(
        &self,
        req: &Request,
    ) -> impl Future<Output = Result<Completion, ClassifiedError>> + Send {
        self.1.lock().unwrap().push(req.tools.len());
        let next = self.0.lock().unwrap().pop_front().unwrap();
        async move { Ok(next) }
    }
}

fn reply(calls: Vec<ToolCall>) -> Completion {
    Completion {
        content: "done".into(),
        tool_calls: calls,
        finish_reason: "stop".into(),
        usage: Usage::default(),
        model: "m".into(),
        request_id: None,
        latency_ms: 1,
        reasoning_content: None,
        provider_raw: None,
    }
}

async fn offered(result: Result<String, String>) -> Vec<usize> {
    let tool = Tool::new(
        ToolSpec {
            name: "fin".into(),
            description: "final".into(),
            parameters: json!({"type": "object"}),
            strict: false,
        },
        move |_: Value| {
            let r = result.clone();
            async move { r }
        },
    );
    let call = ToolCall {
        id: "1".into(),
        name: "fin".into(),
        arguments: json!({}),
    };
    let seen = Arc::new(Mutex::new(Vec::new()));
    let model = Model(
        Arc::new(Mutex::new(vec![reply(vec![call]), reply(vec![])].into())),
        Arc::clone(&seen),
    );
    let config = LoopConfig {
        model: "m".into(),
        max_iterations: 5,
        context_window: 128_000,
        max_token_budget: 0,
        tool_output_soft_cap: DEFAULT_TOOL_OUTPUT_SOFT_CAP,
        retry_backoff: Duration::from_millis(1),
    };
    let mut agent =
        Agent::new(model, config, "sys", vec![tool]).with_final_tools(vec!["fin".into()]);
    agent.run("go").await.unwrap();
    seen.lock().unwrap().clone()
}

#[tokio::test]
async fn tools_go_off_after_a_successful_final_tool_only() {
    assert_eq!(offered(Ok("ok".into())).await, [1, 0]);
    assert_eq!(offered(Err("boom".into())).await, [1, 1]);
}
