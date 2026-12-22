//! Thinking that goes back to the model with its tool calls gives way when
//! the context fills up.
#![allow(clippy::unwrap_used)]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use octipus_agent::{Agent, ChatModel, LoopConfig, Tool};
use octipus_models::{ClassifiedError, Completion, Request, ToolCall, ToolSpec, Usage};
use serde_json::json;

/// Thinks a lot and calls `look` five times, then answers.
#[derive(Clone, Default)]
struct Thinker(Arc<Mutex<Vec<Request>>>);

impl ChatModel for Thinker {
    async fn complete(&self, req: &Request) -> Result<Completion, ClassifiedError> {
        let mut seen = self.0.lock().unwrap();
        seen.push(req.clone());
        let n = seen.len();
        let call = ToolCall {
            id: format!("c{n}"),
            name: "look".into(),
            arguments: json!({ "n": n }),
        };
        Ok(Completion {
            content: if n > 5 { "done".into() } else { String::new() },
            tool_calls: if n > 5 { Vec::new() } else { vec![call] },
            finish_reason: "stop".into(),
            usage: Usage::default(),
            model: "m".into(),
            request_id: None,
            latency_ms: 0,
            reasoning_content: Some(format!("step {n} {}", "because ".repeat(500))),
            provider_raw: None,
        })
    }
}

/// The thinking in the last request, the oldest first.
async fn last_thinking(context_window: usize) -> Vec<String> {
    let model = Thinker::default();
    let look = Tool::new(
        ToolSpec {
            name: "look".into(),
            description: "Look".into(),
            parameters: json!({ "type": "object" }),
            strict: false,
        },
        |_| async { Ok("seen".to_owned()) },
    );
    let config = LoopConfig {
        model: "m".into(),
        max_iterations: 10,
        context_window,
        max_token_budget: 0,
        tool_output_soft_cap: 1000,
        retry_backoff: Duration::from_millis(1),
    };
    let mut agent = Agent::new(model.clone(), config, "You help.", vec![look]);
    agent.run("Look five times.").await.unwrap();
    let seen = model.0.lock().unwrap();
    seen.last()
        .unwrap()
        .messages
        .iter()
        .filter_map(|m| m.reasoning_content.clone())
        .collect()
}

#[tokio::test]
async fn thinking_stays_while_there_is_room() {
    let kept = last_thinking(100_000).await;
    assert_eq!(kept.len(), 5);
    assert!(kept.iter().all(|r| r.contains("because")));
}

#[tokio::test]
async fn old_thinking_is_blanked_when_the_context_fills_up() {
    let kept = last_thinking(3_000).await;
    assert_eq!(kept.len(), 5);
    assert_eq!(kept[0], " ");
    assert!(kept[4].starts_with("step 5 because"));
}
