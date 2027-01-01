//! The optimization experiments: each changes only its own part of the turn,
//! and none of them is on by default.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use octipus_agent::classifier::{Classification, classify_message};
use octipus_agent::prompt::SECURITY_PREAMBLE;
use octipus_agent::service::compose::{ComposeInput, ComposedRoot, compose_root};
use octipus_agent::{Agent, ChatModel, DEFAULT_TOOL_OUTPUT_SOFT_CAP, LoopConfig, Tool, Variants};
use octipus_models::{
    ClassifiedError, Completion, Message, Request, Role, ToolCall, ToolSpec, Usage,
};
use serde_json::{Value, json};

const PREFIX: &str = "Project directory (this is the current directory for the task; use absolute paths below it): /home/u/.octipus/workspace/users/8c2e/workspaces/default/files/eval-runs/50/x-1\n\n";
const PING: &str = "Reply with exactly the word PONG and nothing else.";
const FIX: &str = "The unit tests in this directory fail. Read README.md for the contract they\nencode, then fix ledger.py until `python3 -m unittest discover` passes with\nevery test green. Do not modify test_ledger.py or README.md — only ledger.py.";
const MODULE: &str = "Read BRIEF.md. Write your implementation plan to PLAN.md first, then build what\nthe brief describes in this directory. Keep working until it is finished and you\nbelieve it is correct. Do not modify BRIEF.md.";

fn compose_as(message: &str, class: &Classification, list: &str, lite: bool) -> ComposedRoot {
    compose_root(&ComposeInput {
        message,
        classification: class,
        guard_flags: &[],
        output_mode: "inline",
        output_forced: false,
        spoken: false,
        closing: None,
        lite,
        local: false,
        variants: Variants::parse(list).unwrap(),
        model: "m",
        context_window: Some(128_000),
        session_context: &json!({}),
        workspace_root: std::path::Path::new("/nonexistent/workspace"),
        persona_block: "",
        capabilities: &["skill_bundles"],
        modules_on: &[],
        extra_context: "",
        plugin_sections: &[],
        workspace_instructions: "",
        workspace_repositories: "",
        selected_skills: "",
        companion_autonomy: None,
        companion_tools: None,
        now: chrono::DateTime::UNIX_EPOCH,
    })
}

fn compose(message: &str, list: &str) -> ComposedRoot {
    compose_as(message, &classify_message(message), list, false)
}

fn names(c: &ComposedRoot) -> Vec<&str> {
    c.tools.iter().map(|t| t.name.as_str()).collect()
}

const DELEGATION: &str = "## DELEGATION\n";
const WAITING: &str = "## WAITING FOR BACKGROUND WORK\n";
const ROUTING: &str = "## ROUTING WITHIN THIS ROLE\n";

#[test]
fn guidance_names_only_the_route_the_turn_has() {
    let control = compose(FIX, "");
    let guided = compose(FIX, "route-guidance");
    assert_eq!(names(&control), names(&guided), "same tools, other words");
    assert!(!control.system_prompt.contains("FILE AND COMMAND ROUTE"));
    let text = &guided.system_prompt;
    assert!(text.contains("through `codemode`, with"), "{text}");
    assert!(text.contains("`tools.filesystem__read_file({ path })`"));
    assert!(text.contains("`tools.shell__run({ command })`"));
    assert!(text.contains("`run_skill_script`") && text.contains("only serve registered skills"));

    let direct = compose(FIX, "direct-tools");
    let added: Vec<&str> = names(&direct)
        .into_iter()
        .filter(|n| !names(&control).contains(n))
        .collect();
    assert_eq!(added.len(), 6, "{added:?}");
    for name in added {
        assert!(
            direct.system_prompt.contains(&format!("`{name}`")),
            "{name}"
        );
    }
    assert!(!direct.system_prompt.contains("`tools.filesystem__"));
    // The registered set, which permissions and lookups read, is the same.
    assert_eq!(direct.registered_tool_count, control.registered_tool_count);
}

#[test]
fn slim_moves_details_out_and_keeps_rules_and_tools() {
    for message in [PING, FIX, MODULE] {
        let message = format!("{PREFIX}{message}");
        let (full, slim) = (compose(&message, ""), compose(&message, "slim-prompt"));
        assert_eq!(names(&full), names(&slim));
        for heading in [DELEGATION, WAITING, ROUTING] {
            assert!(full.system_prompt.contains(heading));
            assert!(!slim.system_prompt.contains(heading), "{heading}");
            assert!(!slim.turn_context.contains(heading), "{heading}{message}");
        }
        let saved = full.system_prompt.len() - slim.system_prompt.len();
        assert!(saved > 11_000, "{saved}");
        assert!(slim.system_prompt.starts_with(SECURITY_PREAMBLE));
        for kept in [
            "OUTSIDE CONTENT:",
            "USING VAULT CREDENTIALS:",
            "## TOOLS\n",
            "## CODING\n",
            "## HONESTY\n",
            "## Visible work plans",
            "You hold real tools: finish bounded tasks yourself",
            "Existing permissions still apply.",
        ] {
            assert!(slim.system_prompt.contains(kept), "{kept}");
        }
    }
}

#[test]
fn messages_that_need_the_details_get_them_and_share_one_prefix() {
    let base = compose(PING, "slim-prompt").system_prompt;
    for (message, want) in [
        ("remind me tomorrow to call the bank", WAITING),
        ("Erinnere mich morgen an den Termin", WAITING),
        ("tell me when the deploy is done, monitor it", WAITING),
        ("who is my wife", ROUTING),
        ("save a note about the router", ROUTING),
        ("Notiz: Router neu starten", ROUTING),
        ("take a screenshot of example.com", ROUTING),
        ("delegate this to a specialist", DELEGATION),
        ("review src/main.rs for security bugs", DELEGATION),
        ("Bitte recherchiere die Anbieter", DELEGATION),
    ] {
        let got = compose(message, "slim-prompt");
        assert!(got.turn_context.contains(want), "{message}: {want}");
        assert_eq!(got.system_prompt, base, "{message} changed the prefix");
    }
    // Unsure what the message is: nothing is left out.
    let unsure = compose_as(
        "hm",
        &Classification::fixed("ambiguous", 0.1),
        "slim-prompt",
        false,
    );
    for heading in [DELEGATION, WAITING, ROUTING] {
        assert!(unsure.turn_context.contains(heading), "{heading}");
    }
}

#[test]
fn every_switch_leaves_the_rest_of_the_turn_alone() {
    let control = compose(FIX, "");
    assert_eq!(
        compose(FIX, "recovery").system_prompt,
        control.system_prompt
    );
    assert_eq!(compose(FIX, "recovery").tools, control.tools);
    // The lite tier has its own short prompt.
    let class = classify_message(FIX);
    assert_eq!(
        compose_as(FIX, &class, "slim-prompt", true).system_prompt,
        compose_as(FIX, &class, "", true).system_prompt
    );
}

// ── recovery ──────────────────────────────────────────────────────────────

#[derive(Clone)]
struct Model(Arc<Mutex<VecDeque<Vec<ToolCall>>>>);

impl ChatModel for Model {
    fn complete(
        &self,
        _: &Request,
    ) -> impl Future<Output = Result<Completion, ClassifiedError>> + Send {
        let calls = self.0.lock().unwrap().pop_front().unwrap_or_default();
        async move {
            Ok(Completion {
                content: "done".into(),
                tool_calls: calls,
                finish_reason: "stop".into(),
                usage: Usage::default(),
                model: "m".into(),
                request_id: None,
                latency_ms: 1,
                reasoning_content: None,
                provider_raw: None,
            })
        }
    }
}

fn call(name: &str, arguments: Value) -> ToolCall {
    ToolCall {
        id: format!("{name}-{arguments}"),
        name: name.into(),
        arguments,
    }
}

/// Runs `rounds` against tools that answer with `answer(name, args, nth)`;
/// returns the calls that ran and what the model read.
async fn run(
    recovery: bool,
    rounds: Vec<Vec<ToolCall>>,
    answer: fn(&str, &Value, usize) -> Result<String, String>,
) -> (Vec<String>, Vec<String>) {
    let ran = Arc::new(Mutex::new(Vec::<String>::new()));
    let tools = [
        ("filesystem__read_file", json!(["path"])),
        ("filesystem__write_file", json!(["path", "content"])),
        ("shell__run", json!(["command"])),
        ("run_skill_script", json!(["skill_id", "script"])),
        ("read_skill_resource", json!(["skill_id", "path"])),
    ]
    .into_iter()
    .map(|(name, required)| {
        let ran = Arc::clone(&ran);
        let spec = ToolSpec {
            name: name.into(),
            description: String::new(),
            parameters: json!({"type": "object", "required": required}),
            strict: false,
        };
        Tool::new(spec, move |args: Value| {
            let mut ran = ran.lock().unwrap();
            let nth = ran.iter().filter(|n| *n == name).count();
            ran.push(name.to_owned());
            let out = answer(name, &args, nth);
            async move { out }
        })
    })
    .collect();
    let config = LoopConfig {
        model: "m".into(),
        max_iterations: 20,
        context_window: 128_000,
        max_token_budget: 0,
        tool_output_soft_cap: DEFAULT_TOOL_OUTPUT_SOFT_CAP,
        retry_backoff: Duration::from_millis(1),
    };
    let mut agent = Agent::new(
        Model(Arc::new(Mutex::new(rounds.into()))),
        config,
        "s",
        tools,
    );
    if recovery {
        agent = agent.with_recovery("ROUTE");
    }
    agent.run("go").await.unwrap();
    let read = agent
        .messages()
        .iter()
        .filter(|m: &&Message| m.role == Role::Tool)
        .map(|m| m.content.clone())
        .collect();
    let ran = ran.lock().unwrap().clone();
    (ran, read)
}

fn script(id: &str, path: &str) -> ToolCall {
    call("run_skill_script", json!({"skill_id": id, "script": path}))
}

const UNASSIGNED: &str = "Script execution requires this skill to be assigned to the agent role.";

#[tokio::test]
async fn equivalent_invalid_calls_of_a_batch_get_one_correction() {
    let batch = || {
        vec![
            script("s", "a.py"),
            script("s", "b.py"),
            script("s", "cat README.md"),
            call("filesystem__read_file", json!({"path": "README.md"})),
            call("filesystem__write_file", json!({"path": "x"})),
        ]
    };
    let answer = |name: &str, _: &Value, _| match name {
        "run_skill_script" => Err(UNASSIGNED.to_owned()),
        _ => Ok("text".to_owned()),
    };
    let (ran, read) = run(true, vec![batch(), vec![script("s", "c.py")]], answer).await;
    // The valid read of the batch ran; the write without content did not.
    assert_eq!(ran, ["run_skill_script", "filesystem__read_file"]);
    assert_eq!(read[0], format!("{UNASSIGNED} ROUTE"));
    assert!(read[1].starts_with("Not run: the same problem as call 1"));
    assert!(read[2].starts_with("Not run: the same problem as call 1"));
    assert_eq!(read[3], "text");
    assert!(read[4].contains("missing required arguments: content"));
    assert!(read[5].starts_with("Not run:"), "{}", read[5]);

    let (ran, _) = run(false, vec![batch()], answer).await;
    assert_eq!(ran.len(), 5, "off, every call runs as before");
}

#[tokio::test]
async fn genuine_skill_use_is_untouched() {
    let (ran, read) = run(
        true,
        vec![vec![
            script("s", "scripts/render.py"),
            call(
                "read_skill_resource",
                json!({"skill_id": "s", "path": "examples"}),
            ),
        ]],
        |_, _, _| Ok("out".to_owned()),
    )
    .await;
    assert_eq!(ran.len(), 2);
    assert_eq!(read, ["out", "out"]);
}

#[tokio::test]
async fn only_a_transient_read_runs_again_and_only_once() {
    let read = || call("filesystem__read_file", json!({"path": "a"}));
    let write = || {
        call(
            "filesystem__write_file",
            json!({"path": "a", "content": "b"}),
        )
    };
    let shell = || call("shell__run", json!({"command": "make"}));
    let passes = |_: &str, _: &Value, nth| match nth {
        0 => Err("request timed out".to_owned()),
        _ => Ok("fine".to_owned()),
    };
    let (ran, got) = run(true, vec![vec![read()]], passes).await;
    assert_eq!((ran.len(), got[0].as_str()), (2, "fine"));
    let (ran, _) = run(false, vec![vec![read()]], passes).await;
    assert_eq!(ran.len(), 1);
    // A write or a command may have had its effect before the timeout.
    for one in [write(), shell()] {
        let (ran, got) = run(true, vec![vec![one]], passes).await;
        assert_eq!((ran.len(), got[0].as_str()), (1, "request timed out"));
    }
    let (ran, _) = run(true, vec![vec![read()]], |_, _, _| Err("timed out".into())).await;
    assert_eq!(ran.len(), 2, "bounded");
    let (ran, _) = run(true, vec![vec![read()]], |_, _, _| {
        Err("Permission denied for filesystem.read_file".into())
    })
    .await;
    assert_eq!(ran.len(), 1, "a denial is never retried");
}

#[tokio::test]
async fn a_batch_counts_in_the_order_it_ran() {
    let sh = |c: &str| call("shell__run", json!({"command": c}));
    let denied = |_: &str, _: &Value, _| Err("Permission denied for shell.run".to_owned());
    let (ran, got) = run(true, vec![vec![sh("a"), sh("a"), sh("a")]], denied).await;
    assert_eq!(ran.len(), 1, "one denial answers the batch");
    assert!(got[2].starts_with("Not run:"), "{}", got[2]);
    let (ran, _) = run(false, vec![vec![sh("a"), sh("a"), sh("a")]], denied).await;
    assert_eq!(ran.len(), 3, "off, as before");

    // A read that failed before the write of its own batch may run again.
    let read = || call("filesystem__read_file", json!({"path": "a"}));
    let write = call(
        "filesystem__write_file",
        json!({"path": "a", "content": "b"}),
    );
    let (ran, got) = run(
        true,
        vec![vec![read(), write], vec![read()]],
        |_, args, nth| match (args.get("content"), nth) {
            (None, 0) => Err("No such file or directory".to_owned()),
            _ => Ok("b".to_owned()),
        },
    )
    .await;
    assert_eq!((ran.len(), got[2].as_str()), (3, "b"));

    // A failed script may be polling: it keeps its one retry.
    let poll = || vec![sh("poll")];
    let (ran, _) = run(true, vec![poll(), poll(), poll()], |_, _, _| {
        Err("Script failed (script, 1 tool call): Error: pending".to_owned())
    })
    .await;
    assert_eq!(ran.len(), 2);
}

#[tokio::test]
async fn a_denied_call_is_not_repeated_but_a_changed_one_runs() {
    let sh = |c: &str| vec![call("shell__run", json!({"command": c}))];
    let (ran, got) = run(true, vec![sh("a"), sh("a"), sh("b")], |_, args, _| {
        if args["command"] == "a" {
            Err("Permission denied for shell.run".into())
        } else {
            Ok("ok".into())
        }
    })
    .await;
    assert_eq!(ran.len(), 2);
    assert!(got[1].starts_with("Not run: this exact shell__run call"));
    assert_eq!(got[2], "ok");
}
