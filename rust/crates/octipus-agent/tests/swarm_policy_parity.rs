//! Swarm spawn-policy parity: call graph and fingerprints, runtime role rules
//! and limits, the concurrency and per-user fan-out refusals, the space
//! classification and the child's tool scope run through Node
//! (tests/swarm-policy-peer.ts) and through this crate must give the same
//! answers. `fixtures/swarm-policy.json` is Node's answer, recorded with
//! `RECORD_SWARM_FIXTURE=1`; it keeps the check alive once src/ is gone.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::too_many_lines)]

#[path = "../../octipus-db/tests/common/mod.rs"]
mod common;

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Mutex;

use common::{node_command, repo_root};
use futures_util::future::BoxFuture;
use octipus_agent::swarm::{
    BriefKey, CallGraph, CallGraphs, ChildKind, ChildResult, ChildStatus, FanOutLimiter, GraphNode,
    LevelDefaults, RateDecision, RoleRegistry, RoleRule, ScopeContext, SpaceRole, SpaceToolCall,
    SpawnBrief, SpawnCache, SpawnPolicy, SpawnRequest, SwarmNode, ToolAction, ToolScope,
    build_topic_path, check_user_fan_out, child_tools, clamp_to_role_limits, commenter_may_run,
    concurrency_refusal, is_read_call, personal_only_reason, resolve_child_tools, spawn_child_with,
    spawn_refusal, task_fingerprint, without_personal_only_tools, writes_withheld,
};
use serde_json::{Value, json};

fn fixture() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/swarm-policy.json")
}

const BUILTINS: [&str; 5] = ["general", "coding", "research", "review", "qa"];

fn b(topic: &str, brief: &str) -> Value {
    json!({"topicPath": topic, "taskBrief": brief})
}

fn ops() -> Vec<Value> {
    let mut ops = Vec::new();
    for brief in [
        b("sec / oauth", "Audit the OAuth flow"),
        b("sec / oauth", "  audit   THE oauth\tflow \n"),
        b("sec / oauth", "audit the oauth flow"),
        b("sec/oauth", "audit the oauth flow"),
        b("", ""),
        b("x", "\u{a0}Ünïcode\u{2003}ΣΑΣ\u{feff}"),
        b("x", "a\u{85}b"),
        b("x", "İstanbul ΟΔΟΣ"),
        json!({"topicPath": "t", "taskBrief": "fix", "inputArtifacts": ["b.md", "a.md", "\u{ff61}", "\u{1f600}"]}),
        json!({"topicPath": "t", "taskBrief": "fix", "inputArtifacts": ["a.md", "b.md"]}),
        json!({"topicPath": "t", "taskBrief": "fix", "fork": true}),
        json!({"topicPath": "t|x", "taskBrief": "fix|"}),
    ] {
        ops.push(json!({"fn": "fingerprint", "brief": brief}));
    }
    for parts in [
        json!(["root", "sec", "oauth"]),
        json!(["", "sec", ""]),
        json!(["root", " sec ", "  "]),
        json!(["", "", ""]),
        json!(["a / b", "\u{3000}c\u{3000}", "d"]),
    ] {
        ops.push(json!({"fn": "topicPath", "parts": parts}));
    }

    let s = |session: &str, step: Value| {
        let mut step = step;
        step["session"] = json!(session);
        step
    };
    let check = |session: &str, parent: &str, brief: Value| {
        s(
            session,
            json!({"op": "check", "parent": parent, "brief": brief}),
        )
    };
    let reg = |session: &str, id: &str, parent: &str, topic: &str, brief: Option<Value>| {
        let mut v = json!({"op": "register", "id": id, "parent": parent, "topic": topic, "role": "research"});
        if let Some(b) = brief {
            v["brief"] = b;
        }
        s(session, v)
    };
    // Duplicate, ancestor and parent-topic refusals; reservation and release;
    // per-session isolation; escalation; registry release.
    let brief_a = b("root / a", "research topic A");
    let brief_a_ws = b("root / a", " Research   topic a ");
    let brief_b = b("root / a / b", "dig into B");
    ops.push(json!({"fn": "graph", "steps": [
        s("s1", json!({"op": "root", "id": "r", "topic": "root", "role": "general"})),
        check("s1", "r", brief_a.clone()),
        check("s1", "r", brief_a_ws.clone()),
        check("s2", "r2", brief_a.clone()),
        s("s1", json!({"op": "counts"})),
        s("s2", json!({"op": "counts"})),
        s("s1", json!({"op": "release", "brief": brief_a.clone()})),
        check("s1", "r", brief_a.clone()),
        reg("s1", "c1", "r", "root / a", Some(brief_a.clone())),
        s("s1", json!({"op": "release", "brief": brief_a.clone()})),
        check("s1", "r", brief_a.clone()),
        check("s1", "c1", b("root / a", "other words, same topic as parent")),
        check("s1", "c1", b("root", "back to the root topic")),
        check("s1", "c1", brief_b.clone()),
        reg("s1", "g1", "c1", "root / a / b", Some(brief_b.clone())),
        check("s1", "g1", b("root", "grandchild reaches the root topic")),
        check("s1", "g1", b("root / a", "grandchild reaches its grandparent topic")),
        s("s1", json!({"op": "ancestors", "id": "g1"})),
        s("s1", json!({"op": "ancestors", "id": "r"})),
        s("s1", json!({"op": "ancestors", "id": "nobody"})),
        check("s1", "nobody", b("root", "unknown parent")),
        s("s1", json!({"op": "unregister", "id": "g1"})),
        check("s1", "c1", brief_b.clone()),
        s("s1", json!({"op": "unregister", "id": "nobody"})),
        s("s1", json!({"op": "escalate", "id": "c1"})),
        s("s1", json!({"op": "escalate", "id": "c1"})),
        s("s1", json!({"op": "escalate", "id": "nobody"})),
        s("s1", json!({"op": "root", "id": "r", "topic": "changed", "role": "coding"})),
        check("s1", "r", b("changed", "root re-registration is ignored")),
        s("s1", json!({"op": "counts"})),
        s("s1", json!({"op": "releaseGraph"})),
        s("s1", json!({"op": "counts"})),
        check("s1", "r", brief_a.clone()),
        reg("s1", "noHash", "r", "elsewhere", None),
        s("s1", json!({"op": "counts"})),
    ]}));

    ops.push(json!({"fn": "roles", "builtins": BUILTINS,
        "roles": {
            "lead": {"spawns": ["worker", "research"]},
            "solo": {"spawns": []},
            "worker": {"spawnedBy": ["lead"], "limits": {"maxTokens": 50_000, "maxWallClockMs": 60_000}},
            "capped": {"limits": {"maxTokens": 2_000}},
            "slow": {"limits": {"maxWallClockMs": 20_000}},
        },
        "checks": [
            ["general", "research"], ["general", "ghost"], ["ghost", "research"],
            ["lead", "worker"], ["lead", "research"], ["lead", "coding"],
            ["solo", "research"], ["general", "worker"], ["solo", "worker"],
            ["worker", "lead"], ["general", "capped"],
        ],
        "clamps": [
            ["worker", 800_000, 3_600_000], ["worker", 10_000, 30_000],
            ["capped", 800_000, 3_600_000], ["slow", 300_000, 1_800_000],
            ["general", 800_000, 3_600_000], ["ghost", 800_000, 3_600_000],
        ],
    }));

    for (kind, running, max) in [
        ("agent", 9, 10),
        ("agent", 10, 10),
        ("subagent", 11, 10),
        ("agent", 0, 1),
    ] {
        ops.push(json!({"fn": "concurrency", "kind": kind, "running": running, "max": max}));
    }
    for (user, decision) in [
        (
            "u1",
            json!({"allowed": true, "remaining": 29, "retryAfter": 0}),
        ),
        (
            "u1",
            json!({"allowed": false, "remaining": 0, "retryAfter": 17}),
        ),
        (
            "u2",
            json!({"allowed": false, "remaining": 0, "retryAfter": 1}),
        ),
        ("u1", json!("throw")),
        (
            "",
            json!({"allowed": false, "remaining": 0, "retryAfter": 9}),
        ),
    ] {
        ops.push(json!({"fn": "userFanOut", "userId": user, "decision": decision}));
    }

    for (tool_id, action, name) in [
        ("notes", "write", Some("create_note")),
        ("notes", "read", Some("read_note")),
        ("scheduling", "read", Some("list_jobs")),
        ("monitor", "create", None),
        ("agent", "remember_this", Some("remember_this")),
        ("notes", "sync_vault", Some("sync_vault")),
        ("knowledge", "index_file", Some("index_file")),
        ("cli-native:Write", "Write", Some("Write")),
        ("cli-native:Read", "Read", Some("Read")),
        ("google-workspace", "gmail_read", Some("gmail_read")),
        ("google-workspace", "gmail_send", Some("gmail_send")),
        ("microsoft365", "list_events", Some("list_events")),
        ("messaging", "send_message", Some("send_message")),
        ("messaging", "channel_history", Some("channel_history")),
        ("mcp", "server.get_issue", Some("mcp_call_tool")),
        ("mcp", "server.createIssue", Some("mcp_call_tool")),
        ("mcp", "server.getIssue", None),
        ("mcp", "mcp_list_tools", Some("mcp_list_tools")),
        ("mcp", "getter", None),
        ("browser-ext", "screenshot", Some("screenshot")),
        ("browser-ext", "cookies", Some("cookies")),
        ("data", "query", Some("query")),
        ("data", "execute", Some("execute")),
        ("github", "create_pr", Some("create_pr")),
        ("github", "pr_checks", Some("pr_checks")),
        ("plugin-x", "do_thing", Some("do_thing")),
        ("plugin-x", "list", Some("list_things")),
        ("plugin-x", "fetch_x", Some("fetch_x")),
        ("tasks", "add_task_comment", Some("add_task_comment")),
        ("plugin-y", "x", Some("")),
        ("filesystem", "read_file", Some("read_file")),
        ("space_memory", "write", Some("remember_for_space")),
    ] {
        let mut call = json!({"toolId": tool_id, "action": action});
        if let Some(n) = name {
            call["toolName"] = json!(n);
        }
        ops.push(json!({"fn": "space", "call": call}));
    }

    let role_tools = json!([
        {"name": "filesystem__read_file", "toolId": "filesystem"},
        {"name": "filesystem__write_file", "toolId": "filesystem"},
        {"name": "filesystem__create_directory", "toolId": "filesystem"},
        {"name": "notes__create_note", "toolId": "notes"},
        {"name": "notes__sync_vault", "toolId": "notes"},
        {"name": "scheduling__create_job", "toolId": "scheduling"},
        {"name": "mcp_call_tool", "toolId": "mcp", "action": "dynamic"},
        {"name": "monitor__check", "toolId": "monitor", "action": "dynamic"},
        {"name": "messaging__send", "toolId": "messaging"},
        {"name": "messaging__history", "toolId": "messaging", "readOnly": true},
        {"name": "google-workspace__gmail_send", "toolId": "google-workspace", "action": "gmail_read"},
        {"name": "plugin__act", "toolId": "plugin-x"},
        {"name": "plugin__search", "toolId": "plugin-x", "action": "search"},
        {"name": "update_skill"},
        {"name": "spawn_child"},
        {"name": "reflect", "toolId": "agent"},
        {"name": "shell__run", "toolId": "shell"},
    ]);
    let everything = json!([
        "filesystem",
        "notes",
        "scheduling",
        "mcp",
        "monitor",
        "messaging",
        "google-workspace",
        "plugin-x",
        "update_skill",
        "spawn_child",
        "agent",
        "shell"
    ]);
    for (allowed, plan, space, trigger) in [
        (everything.clone(), false, Value::Null, Value::Null),
        (everything.clone(), true, Value::Null, Value::Null),
        (everything.clone(), false, json!("editor"), json!("user")),
        (everything.clone(), false, json!("owner"), json!("listen")),
        (everything.clone(), false, json!("commenter"), json!("user")),
        (everything.clone(), true, json!("viewer"), Value::Null),
        (everything.clone(), false, json!("guest"), json!("room")),
        (
            json!(["filesystem", "spawn_child", "reflect"]),
            false,
            Value::Null,
            Value::Null,
        ),
        (json!([]), false, json!("owner"), json!("user")),
    ] {
        ops.push(
            json!({"fn": "tools", "parentAllowed": allowed, "roleTools": role_tools,
            "planMode": plan, "space": space, "trigger": trigger}),
        );
    }
    for (mode, session) in [
        ("hit", "alice-session"),
        ("hit", "bob-session"),
        ("miss", "alice-session"),
        ("error", "alice-session"),
    ] {
        ops.push(json!({"fn": "cache", "mode": mode, "session": session}));
    }
    ops
}

// ── Rust side ──────────────────────────────────────────────────────────

fn s(v: &Value, k: &str) -> String {
    v[k].as_str().unwrap_or_default().to_owned()
}

fn strings(v: &Value) -> Vec<String> {
    v.as_array()
        .map(|a| a.iter().map(|x| x.as_str().unwrap().to_owned()).collect())
        .unwrap_or_default()
}

fn fingerprint(v: &Value) -> String {
    let artifacts = strings(&v["inputArtifacts"]);
    task_fingerprint(&BriefKey {
        topic_path: &s(v, "topicPath"),
        task_brief: &s(v, "taskBrief"),
        input_artifacts: &artifacts,
        fork: v["fork"].as_bool().unwrap_or(false),
    })
}

fn graph_step(graphs: &CallGraphs, st: &Value) -> Value {
    let g = graphs.get(&s(st, "session"));
    match st["op"].as_str().unwrap() {
        "root" => {
            g.register_root(&s(st, "id"), &s(st, "topic"), &s(st, "role"));
            Value::Null
        }
        "check" => {
            let br = &st["brief"];
            let artifacts = strings(&br["inputArtifacts"]);
            let key = BriefKey {
                topic_path: &s(br, "topicPath"),
                task_brief: &s(br, "taskBrief"),
                input_artifacts: &artifacts,
                fork: br["fork"].as_bool().unwrap_or(false),
            };
            match g.check_spawn(&s(st, "parent"), &key) {
                Ok(fp) => json!({"fingerprint": fp}),
                Err(d) => json!({"existing": d.existing_node_id, "notice": d.parent_notice}),
            }
        }
        "register" => {
            g.register(GraphNode {
                id: s(st, "id"),
                parent_node_id: Some(s(st, "parent")),
                topic_path: s(st, "topic"),
                role: s(st, "role"),
                brief_hash: if st["brief"].is_null() {
                    String::new()
                } else {
                    fingerprint(&st["brief"])
                },
                expert_id: None,
                escalation_used: false,
            });
            Value::Null
        }
        "release" => {
            g.release_fingerprint(&fingerprint(&st["brief"]));
            Value::Null
        }
        "unregister" => {
            g.unregister_fingerprint(&s(st, "id"));
            Value::Null
        }
        "escalate" => {
            let id = s(st, "id");
            json!({"marked": g.mark_escalated(&id), "escalated": g.has_escalated(&id)})
        }
        "ancestors" => json!(
            g.ancestors(&s(st, "id"))
                .into_iter()
                .map(|n| n.id)
                .collect::<Vec<_>>()
        ),
        "counts" => json!(g.counts()),
        "releaseGraph" => {
            graphs.release(&s(st, "session"));
            Value::Null
        }
        other => panic!("unknown graph step {other}"),
    }
}

fn registry(op: &Value) -> RoleRegistry {
    let mut roles: RoleRegistry = BUILTINS
        .iter()
        .map(|r| ((*r).to_owned(), RoleRule::default()))
        .collect();
    for (id, def) in op["roles"].as_object().unwrap() {
        let opt = |k: &str| def.get(k).map(strings);
        roles.insert(
            id.clone(),
            RoleRule {
                spawns: opt("spawns"),
                spawned_by: opt("spawnedBy"),
                max_tokens: def["limits"]["maxTokens"].as_u64(),
                max_wall_clock_ms: def["limits"]["maxWallClockMs"].as_u64(),
            },
        );
    }
    roles
}

struct Fixed(Mutex<Value>);

struct CacheProbe {
    mode: String,
    queries: Mutex<Vec<Value>>,
}

impl SpawnCache for CacheProbe {
    fn lookup<'a>(
        &'a self,
        session: &'a str,
        hash: &'a str,
    ) -> BoxFuture<'a, Result<Option<ChildResult>, String>> {
        self.queries.lock().unwrap().push(json!([session, hash]));
        Box::pin(async move {
            match self.mode.as_str() {
                "error" => Err("cache unavailable".to_owned()),
                "miss" => Ok(None),
                "hit" => {
                    let mut r = ChildResult::new(
                        "cached-node".to_owned(),
                        ChildKind::Subagent,
                        ChildStatus::Ok,
                        Some("stored answer".to_owned()),
                        1234,
                        Some("original note".to_owned()),
                    );
                    r.duration_ms = 9;
                    Ok(Some(r))
                }
                other => panic!("cache mode {other}"),
            }
        })
    }
}

fn cache_decision(op: &Value) -> Value {
    let graph = CallGraph::new(s(op, "session"));
    let cache = CacheProbe {
        mode: s(op, "mode"),
        queries: Mutex::default(),
    };
    let defaults = LevelDefaults::default();
    let root = SwarmNode::root_on("p", "general", "root", &defaults);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let r = rt.block_on(spawn_child_with(
        &root,
        SpawnRequest {
            id: "new-node".to_owned(),
            role: "research".to_owned(),
            task_brief: "cached work".to_owned(),
        },
        &SpawnBrief {
            topic: "cached".to_owned(),
            ..SpawnBrief::default()
        },
        &defaults,
        SpawnPolicy {
            graph: Some(&graph),
            cache: Some(&cache),
            ..SpawnPolicy::default()
        },
        |_| async { Ok("miss ran worker".to_owned()) },
    ));
    let (result, error) = match r {
        Err(e) => (Value::Null, json!(e.0)),
        Ok(r) if r.status == ChildStatus::CacheHit => (
            json!({
                "nodeId": r.node_id, "kind": r.kind.as_str(), "status": r.status.as_str(),
                "output": r.output, "usedTokens": r.used_tokens, "durationMs": r.duration_ms, "notes": r.notes,
            }),
            Value::Null,
        ),
        Ok(r) => {
            assert_eq!(r.output.as_deref(), Some("miss ran worker"));
            (Value::Null, Value::Null)
        }
    };
    json!({"queries": *cache.queries.lock().unwrap(), "result": result, "error": error})
}

impl FanOutLimiter for Fixed {
    fn check<'a>(
        &'a self,
        _user: &'a str,
        _limit: u32,
    ) -> BoxFuture<'a, Result<RateDecision, String>> {
        let d = self.0.lock().unwrap().clone();
        Box::pin(async move {
            if d == json!("throw") {
                return Err("kv unavailable".to_owned());
            }
            Ok(RateDecision {
                allowed: d["allowed"].as_bool().unwrap(),
                remaining: u32::try_from(d["remaining"].as_u64().unwrap()).unwrap(),
                retry_after_s: d["retryAfter"].as_u64().unwrap(),
            })
        })
    }
}

fn space_role(v: &Value) -> Option<SpaceRole> {
    Some(match v.as_str()? {
        "owner" => SpaceRole::Owner,
        "editor" => SpaceRole::Editor,
        "commenter" => SpaceRole::Commenter,
        "viewer" => SpaceRole::Viewer,
        "guest" => SpaceRole::Guest,
        other => panic!("role {other}"),
    })
}

fn tool(v: &Value) -> ToolScope {
    ToolScope {
        name: s(v, "name"),
        tool_id: v["toolId"].as_str().map(str::to_owned),
        action: match v["action"].as_str() {
            None => ToolAction::Default,
            Some("dynamic") => ToolAction::Dynamic,
            Some(a) => ToolAction::Named(a.to_owned()),
        },
        read_only: v["readOnly"].as_bool().unwrap_or(false),
    }
}

fn names(ts: &[ToolScope]) -> Vec<String> {
    ts.iter().map(|t| t.name.clone()).collect()
}

fn refusal_json(r: Option<octipus_agent::swarm::ChildResult>) -> Value {
    r.map_or(
        Value::Null,
        |r| json!({"status": r.status.as_str(), "kind": r.kind.as_str(), "notes": r.notes}),
    )
}

fn rust(op: &Value) -> Value {
    match op["fn"].as_str().unwrap() {
        "cache" => cache_decision(op),
        "fingerprint" => json!(fingerprint(&op["brief"])),
        "topicPath" => {
            let p = strings(&op["parts"]);
            json!(build_topic_path(&p[0], &p[1], &p[2]))
        }
        "graph" => {
            let graphs = CallGraphs::default();
            json!(
                op["steps"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|st| graph_step(&graphs, st))
                    .collect::<Vec<_>>()
            )
        }
        "roles" => {
            let roles = registry(op);
            let builtin_rules: Vec<Value> = strings(&op["builtins"])
                .iter()
                .map(|id| json!({"id": id, "registered": true, "spawns": null, "spawnedBy": null, "limits": null}))
                .collect();
            let refusals: Vec<Value> = op["checks"]
                .as_array()
                .unwrap()
                .iter()
                .map(|c| {
                    json!(spawn_refusal(
                        &roles,
                        c[0].as_str().unwrap(),
                        c[1].as_str().unwrap()
                    ))
                })
                .collect();
            let clamps: Vec<Value> = op["clamps"]
                .as_array()
                .unwrap()
                .iter()
                .map(|c| {
                    let (t, w) = clamp_to_role_limits(
                        &roles,
                        c[0].as_str().unwrap(),
                        c[1].as_u64().unwrap(),
                        c[2].as_u64().unwrap(),
                    );
                    json!({"tokens": t, "wallClockMs": w})
                })
                .collect();
            json!({"builtinRules": builtin_rules, "refusals": refusals, "clamps": clamps})
        }
        "concurrency" => {
            let (running, max) = (op["running"].as_u64().unwrap(), op["max"].as_u64().unwrap());
            let kind = if op["kind"] == "agent" {
                ChildKind::Agent
            } else {
                ChildKind::Subagent
            };
            refusal_json(
                (running >= max).then(|| concurrency_refusal(kind, usize::try_from(max).unwrap())),
            )
        }
        "userFanOut" => {
            let limiter = Fixed(Mutex::new(op["decision"].clone()));
            let rt = tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap();
            refusal_json(rt.block_on(check_user_fan_out(&limiter, &s(op, "userId"), 30, "p", "t")))
        }
        "space" => {
            let c = &op["call"];
            let (tool_id, action) = (s(c, "toolId"), s(c, "action"));
            let call = SpaceToolCall {
                tool_id: &tool_id,
                action: &action,
                tool_name: c["toolName"].as_str(),
            };
            json!({"reason": personal_only_reason(&call), "read": is_read_call(&call), "commenter": commenter_may_run(&call)})
        }
        "tools" => {
            let allowed: HashSet<String> = strings(&op["parentAllowed"]).into_iter().collect();
            let role: Vec<ToolScope> = op["roleTools"]
                .as_array()
                .unwrap()
                .iter()
                .map(tool)
                .collect();
            let space = space_role(&op["space"]);
            let trigger = op["trigger"].as_str();
            let resolved = names(&resolve_child_tools(&allowed, role.clone()));
            let ctx = ScopeContext {
                plan_mode: op["planMode"].as_bool().unwrap(),
                space,
                trigger,
            };
            json!({
                "resolved": resolved,
                "personal": names(&without_personal_only_tools(role.clone())),
                "withheld": space.map(|r| writes_withheld(r, trigger)),
                "child": names(&child_tools(&allowed, role, ctx)),
            })
        }
        other => panic!("unknown op {other}"),
    }
}

fn node(ops: &[Value]) -> Vec<Value> {
    let out = node_command(
        "postgres://unused@127.0.0.1:1/unused",
        &repo_root().join("rust/crates/octipus-agent/tests/swarm-policy-peer.ts"),
    )
    .arg(Value::Array(ops.to_vec()).to_string())
    .output()
    .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "swarm policy peer failed:\n{stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_str(stdout.lines().last().unwrap()).unwrap()
}

fn recorded() -> Vec<Value> {
    let text = std::fs::read_to_string(fixture())
        .expect("fixtures/swarm-policy.json (record with RECORD_SWARM_FIXTURE=1)");
    serde_json::from_str(&text).unwrap()
}

/// Node and Rust give equal answers; Node's answer is still the fixture.
#[test]
fn rust_matches_node() {
    let ops = ops();
    let from_node = node(&ops);
    assert_eq!(from_node.len(), ops.len());
    for (i, op) in ops.iter().enumerate() {
        assert_eq!(rust(op), from_node[i], "op {i} differs from Node: {op}");
    }
    let from_node = Value::Array(from_node);
    if std::env::var_os("RECORD_SWARM_FIXTURE").is_some() {
        let mut text = serde_json::to_string_pretty(&from_node).unwrap();
        text.push('\n');
        std::fs::write(fixture(), text).unwrap();
    }
    assert_eq!(
        from_node,
        Value::Array(recorded()),
        "Node moved away from the recorded fixture"
    );
}

/// The crate alone against the recorded fixture (survives phase 6).
#[test]
fn rust_matches_the_recorded_fixture() {
    let ops = ops();
    let recorded = recorded();
    assert_eq!(recorded.len(), ops.len(), "fixture and ops out of step");
    for (i, op) in ops.iter().enumerate() {
        assert_eq!(
            rust(op),
            recorded[i],
            "op {i} differs from the fixture: {op}"
        );
    }
}

/// The fixture exercises every refusal it claims to.
#[test]
fn fixture_is_not_degenerate() {
    let text = Value::Array(recorded()).to_string();
    for needle in [
        "already handled by node",
        "is already in flight elsewhere",
        "is identical to parent",
        "already covered by ancestor",
        "may not spawn other agents",
        "may spawn only",
        "may be spawned only by",
        "is not registered",
        "Max concurrent agents (10) reached",
        "user_rate_limit: max 30 spawns/minute per user (retry in 17s)",
        "acts on your personal account",
        "writes through your personal connection",
        "is not known to act only on the space",
        "\"withheld\":true",
        "\"withheld\":false",
        "\"status\":\"cache_hit\"",
        "stored answer",
        "original note",
        "cache unavailable",
    ] {
        assert!(text.contains(needle), "fixture lacks {needle}");
    }
}
