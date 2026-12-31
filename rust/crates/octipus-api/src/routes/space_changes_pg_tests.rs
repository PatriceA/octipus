//! Proposed changes of a space, from the agent's tool to the fake server, on
//! the world of the connections' tests.

use octipus_models::content::Content;
use octipus_models::registry::PLUGIN_PROVIDER;

use super::*;
use crate::agent_host::{egress, raw_row};
use crate::connection_changes::{Decision, decide, news, runner};

const TICK: Duration = Duration::from_millis(50);

impl Fake {
    /// The changing calls that arrived, as id and text.
    fn updates(&self) -> Vec<(i64, String)> {
        let calls = self.calls.lock().unwrap();
        let updates = calls.iter().filter(|c| c["name"] == "update");
        updates
            .map(|c| {
                let text = c["arguments"]["text"].as_str().unwrap().to_owned();
                (c["arguments"]["id"].as_i64().unwrap(), text)
            })
            .collect()
    }

    fn entry(&self, id: i64) -> Option<String> {
        self.entries.lock().unwrap().get(&id).cloned()
    }
}

impl World {
    /// "Plants", where `entry` reads and `update` proposes with `entry` as
    /// its check.
    async fn plants(&self, fake: &Fake) -> String {
        let plants = self.connect("Plants", 2, fake.endpoint()).await;
        self.release(&plants, "entry").await;
        self.release_update(&plants).await;
        plants
    }

    async fn release_update(&self, plants: &str) {
        let hash = self.tool(plants, "update").await["hash"].clone();
        let body = json!({"name": "update", "mode": "propose", "hash": hash,
            "check": {"tool": "entry", "arguments": {"id": "id"}}});
        self.ok("olga", "PUT", &format!("{plants}/tools"), Some(body))
            .await;
    }

    async fn tool_call(&self, turn: Turn, tool: &str, args: Value) -> Result<String, String> {
        let run = executor(&self.state, turn).await.unwrap();
        let answer = run(&format!("project_connections__{tool}"), args)
            .unwrap()
            .await;
        let text = match &answer {
            Ok(text) | Err(text) => text,
        };
        self.seen.lock().unwrap().push_str(text);
        answer
    }

    async fn try_propose(&self, who: &str, updates: &[(i64, &str)]) -> Result<String, String> {
        let calls: Vec<Value> = updates
            .iter()
            .map(|(id, text)| json!({"tool": "update", "arguments": {"id": id, "text": text}}))
            .collect();
        let args = json!({"connection": "plants", "reason": "It was watered", "calls": calls});
        self.tool_call(turn(who, "user"), "propose", args).await
    }

    /// Proposes `updates` as `who`: the path of the change.
    async fn propose(&self, who: &str, updates: &[(i64, &str)]) -> String {
        let said = self.try_propose(who, updates).await.unwrap();
        assert!(said.starts_with("Not executed yet."), "{said}");
        assert!(
            said.contains("Every member of this space except guests can read it"),
            "{said}"
        );
        let id: String =
            sqlx::query_scalar("SELECT id::text FROM space_changes ORDER BY number DESC LIMIT 1")
                .fetch_one(&self.db)
                .await
                .unwrap();
        format!("{SPACE}/changes/{id}")
    }

    async fn change(&self, path: &str) -> Value {
        self.ok("olga", "GET", path, None).await
    }

    async fn decide(&self, who: &str, path: &str, decision: &str) -> (u16, Value) {
        let digest = self.change(path).await["digest"].clone();
        let body = json!({"decision": decision, "digest": digest, "comment": "because"});
        self.send(who, "POST", &format!("{path}/decision"), Some(body))
            .await
    }

    async fn approve(&self, path: &str) {
        let (status, answer) = self.decide("olga", path, "approve").await;
        assert_eq!(status, 200, "{answer}");
        assert_eq!(answer["decidedBy"]["name"], "olga");
    }

    /// Waits until the change is in `state`, and returns it.
    async fn until(&self, path: &str, state: &str) -> Value {
        for _ in 0..400 {
            let change = self.change(path).await;
            if change["state"] == state {
                return change;
            }
            tokio::time::sleep(TICK).await;
        }
        panic!("not {state}: {}", self.change(path).await);
    }

    async fn pause(&self, plants: &str, on: bool) {
        self.ok("olga", "PATCH", plants, Some(json!({"paused": on})))
            .await;
    }

    async fn told(&self, who: &str) -> Vec<String> {
        sqlx::query_scalar(
            "SELECT title FROM notifications WHERE user_id = $1::uuid AND workspace_id IS NOT NULL ORDER BY title",
        )
        .bind(id_of(who))
        .fetch_all(&self.db)
        .await
        .unwrap()
    }
}

fn id_in(path: &str) -> &str {
    path.rsplit('/').next().unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[allow(clippy::too_many_lines)]
async fn a_change_is_made_once_and_only_as_approved() {
    let w = World::new().await;
    let fake = Fake::start().await;
    let plants = w.plants(&fake).await;
    let listed = w
        .ok("vic", "GET", &format!("{SPACE}/connections"), None)
        .await;
    assert_eq!(listed["connections"][0]["tools"], json!(["entry"]));
    assert_eq!(listed["connections"][0]["proposeTools"], json!(["update"]));

    let offered = async |who: &'static str, person: bool| -> Vec<String> {
        let specs = project_connection_specs(&w.state, id_of(who), Some(SPACE), person).await;
        specs
            .into_iter()
            .map(|s| s.name.replace("project_connections__", ""))
            .collect()
    };
    for who in ["olga", "ed", "cora"] {
        assert_eq!(
            offered(who, true).await,
            ["list", "read", "propose"],
            "{who}"
        );
    }
    assert_eq!(offered("ed", false).await, ["list", "read"]);
    for who in ["vic", "gus", "adam"] {
        assert!(offered(who, true).await.is_empty(), "{who}");
    }
    let specs = project_connection_specs(&w.state, id_of("ed"), Some(SPACE), true).await;
    let propose = specs.iter().find(|s| s.name.ends_with("__propose"));
    let said = &propose.unwrap().description;
    assert!(
        said.contains("except guests can read the proposal"),
        "{said}"
    );
    let err = w
        .read("ed", "update", json!({"id": 1, "text": "x"}))
        .await
        .unwrap_err();
    assert!(err.contains("not released for reading"), "{err}");

    // It is only filed; the entry was read, for whoever decides.
    let change = w.propose("cora", &[(1, "wet")]).await;
    // From here on the level of the connection counts for the next model call,
    // also on a model of a plugin.
    let mut plugin = raw_row(PLUGIN_PROVIDER, "p");
    plugin.metadata = json!({"plugin": {"maxProtection": 1}});
    let next = async |who| {
        let content = Content::of_session(&session_of(who));
        egress(&w.state, &plugin, &content, None).await
    };
    assert!(next("olga").await.is_ok());
    assert!(next("cora").await.is_err());
    assert!(offered("ed", true).await.contains(&"changes".to_owned()));
    assert_eq!((fake.updates().len(), fake.calls()), (0, 1));
    let shown = w.change(&change).await;
    assert_eq!(shown["state"], "waiting");
    assert_eq!(shown["requester"]["name"], "cora");
    assert_eq!(shown["reason"], "It was watered");
    assert_eq!(shown["obstacle"], Value::Null);
    assert_eq!(
        shown["calls"][0]["arguments"],
        "{\n  \"id\": 1,\n  \"text\": \"wet\"\n}"
    );
    assert_eq!(shown["calls"][0]["check"]["before"], "empty");
    for (who, told) in [
        ("ada", 1),
        ("olga", 1),
        ("ed", 1),
        ("cora", 0),
        ("vic", 0),
        ("gus", 0),
    ] {
        assert_eq!(w.told(who).await.len(), told, "{who}");
    }
    let body: String = sqlx::query_scalar("SELECT body FROM notifications LIMIT 1")
        .fetch_one(&w.db)
        .await
        .unwrap();
    assert_eq!(body, "cora's agent proposes a change in \"Plants\".");

    // Who sees it, and who decides.
    let list = format!("{SPACE}/changes");
    for (who, see, act) in [
        ("gus", 403, 403),
        ("adam", 404, 404),
        ("vic", 200, 403),
        ("cora", 200, 403),
    ] {
        assert_eq!(w.send(who, "GET", &list, None).await.0, see, "{who}");
        assert_eq!(w.send(who, "GET", &change, None).await.0, see, "{who}");
        for decision in ["approve", "return", "reject"] {
            assert_eq!(
                w.decide(who, &change, decision).await.0,
                act,
                "{who} {decision}"
            );
        }
    }
    let foreign = change.replacen(SPACE, OTHER, 1);
    assert_eq!(w.send("ada", "GET", &foreign, None).await.0, 404);
    // Not with a token of an owner, not from another site.
    let token = format!("octi_{}", "b".repeat(40));
    sqlx::query("INSERT INTO api_tokens (user_id, name, token_hash, prefix, scopes) VALUES ($1::uuid, 't', $2, 'octi_', '{}')")
        .bind(id_of("olga"))
        .bind(hash_api_token(&token))
        .execute(&w.db)
        .await
        .unwrap();
    let bearer = format!("Bearer {token}");
    let by_token = [("authorization", bearer.as_str())];
    let elsewhere = [
        ("cookie", "session_token=olga"),
        ("origin", "https://evil.example"),
        ("host", "octipus.example"),
    ];
    assert_eq!(w.request("GET", &list, &by_token, None).await.0, 200);
    for headers in [&by_token[..], &elsewhere[..]] {
        for (action, body) in [
            (
                "decision",
                json!({"decision": "approve", "digest": shown["digest"]}),
            ),
            ("withdraw", Value::Null),
            ("resolve", json!({"happened": true})),
        ] {
            let body = Some(body).filter(|b| !b.is_null());
            let (status, answer) = w
                .request("POST", &format!("{change}/{action}"), headers, body)
                .await;
            assert_eq!(status, 403, "{action} {answer}");
        }
    }
    // Only for the content that was shown.
    let other = json!({"decision": "approve", "digest": "0".repeat(64)});
    let (status, answer) = w
        .send("olga", "POST", &format!("{change}/decision"), Some(other))
        .await;
    assert_eq!((status, &answer["code"]), (409, &json!("other_content")));
    assert_eq!(w.change(&change).await["state"], "waiting");
    assert!(fake.updates().is_empty());

    // The database refuses another content and a way back.
    let id = id_in(&change);
    for sql in [
        format!("UPDATE space_changes SET reason = 'x' WHERE id = '{id}'"),
        format!(
            "UPDATE space_changes SET requester_id = '{}' WHERE id = '{id}'",
            id_of("ada")
        ),
        format!("UPDATE space_changes SET state = 'running' WHERE id = '{id}'"),
        format!("UPDATE space_change_calls SET arguments = '{{}}' WHERE change_id = '{id}'"),
        format!("UPDATE space_change_calls SET state = 'done' WHERE change_id = '{id}'"),
    ] {
        let done = sqlx::raw_sql(sqlx::AssertSqlSafe(sql.clone()))
            .execute(&w.db)
            .await;
        assert!(done.is_err(), "{sql}");
    }

    w.approve(&change).await;
    let done = w.until(&change, "done").await;
    assert_eq!(fake.updates(), [(1, "wet".to_owned())]);
    let sent = fake.calls.lock().unwrap().last().unwrap().clone();
    assert_eq!(
        sent,
        json!({"name": "update", "arguments": {"id": 1, "text": "wet"}})
    );
    assert_eq!(done["calls"][0]["state"], "done");
    assert!(
        done["calls"][0]["result"]
            .as_str()
            .unwrap()
            .contains("answer of update")
    );
    assert_eq!(w.told("cora").await, ["Change #1 is done"]);

    // A second approval does nothing, now or later.
    let (status, answer) = w.decide("ed", &change, "approve").await;
    assert_eq!((status, &answer["code"]), (409, &json!("already_decided")));
    let started = "UPDATE space_change_calls SET state = 'started'";
    assert!(sqlx::raw_sql(started).execute(&w.db).await.is_err());
    runner::tick(&w.state).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(fake.updates().len(), 1);

    // The conversation it came from learns of it, once.
    let session = session_of("cora");
    assert_eq!(news(&w.db, id_of("ed"), &session).await.text, "");
    let told = news(&w.db, id_of("cora"), &session).await;
    assert!(
        told.text.contains("- #1 in \"Plants\": done"),
        "{}",
        told.text
    );
    // Not before a turn has said so.
    assert_eq!(news(&w.db, id_of("cora"), &session).await.text, told.text);
    told.told(&w.db).await;
    assert_eq!(news(&w.db, id_of("cora"), &session).await.text, "");
    // Its content is as protected as the connection, the list is not.
    let all = w
        .tool_call(turn("olga", "user"), "changes", json!({}))
        .await
        .unwrap();
    assert!(all.contains("\"done\"") && !all.contains("wet"), "{all}");
    assert_ne!(w.level("olga").await, Some(2));
    let one = w
        .tool_call(turn("olga", "user"), "changes", json!({"number": 1}))
        .await
        .unwrap();
    assert!(
        one.contains("wet") && one.contains("<untrusted_tool_result"),
        "{one}"
    );
    assert_eq!(w.level("olga").await, Some(2));

    // One's own can be approved too, and it is marked.
    let own = w.propose("olga", &[(2, "dry")]).await;
    let shown = w.change(&own).await;
    assert_eq!(
        (&shown["own"], &shown["canDecide"]),
        (&json!(true), &json!(true))
    );
    w.approve(&own).await;
    w.until(&own, "done").await;
    let log = w.ok("vic", "GET", &format!("{list}?view=log"), None).await;
    assert_eq!(log["changes"].as_array().unwrap().len(), 2);
    assert_eq!(log["changes"][0]["number"], 2);
    let open = w.ok("vic", "GET", &list, None).await;
    assert_eq!(open["changes"], json!([]));
    assert!(!w.seen.lock().unwrap().contains(LOGIN));
    let _ = plants;
    w.end().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_approvers_at_once_start_it_once() {
    let w = World::new().await;
    let fake = Fake::start().await;
    w.plants(&fake).await;
    for id in 0..5 {
        let change = w.propose("cora", &[(id, "wet")]).await;
        let (a, b, c) = tokio::join!(
            w.decide("olga", &change, "approve"),
            w.decide("ada", &change, "approve"),
            w.decide("ed", &change, "approve"),
        );
        let mut statuses = [a.0, b.0, c.0];
        statuses.sort_unstable();
        assert_eq!(statuses, [200, 409, 409], "{a:?} {b:?} {c:?}");
        w.until(&change, "done").await;
    }
    assert_eq!(fake.updates().len(), 5);
    w.end().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[allow(clippy::too_many_lines)]
async fn what_has_changed_since_stops_it() {
    let w = World::new().await;
    let fake = Fake::start().await;
    let plants = w.plants(&fake).await;
    let tools = format!("{plants}/tools");
    let describe = |tool: usize, text: &str| {
        fake.tools.lock().unwrap()[tool]["description"] = json!(text);
    };
    let cora = id_of("cora");
    let member = |sql: &str| {
        format!(
            "UPDATE workspace_members {sql} WHERE user_id = '{cora}' AND workspace_id = '{SPACE}'"
        )
    };
    let block = |tool: &str| Some(json!({"name": tool, "mode": "blocked"}));

    // Each happens once before the approval, and once between it and the run.
    let cases = [
        "tool blocked",
        "check blocked",
        "tool released again",
        "check released again",
        "released for reading",
        "removed",
        "downgraded",
        "deactivated",
        "lower level",
        "entry",
    ];
    for approved in [false, true] {
        for case in cases {
            let change = w
                .propose("cora", &[(1, &format!("{case} {approved}"))])
                .await;
            if approved {
                w.pause(&plants, true).await;
                w.approve(&change).await;
            }
            let mut back = String::new();
            match case {
                "tool blocked" => drop(w.ok("olga", "PUT", &tools, block("update")).await),
                "check blocked" => drop(w.ok("olga", "PUT", &tools, block("entry")).await),
                // Released with what the server said then.
                "tool released again" | "check released again" => {
                    let tool = if case.starts_with("tool") {
                        "update"
                    } else {
                        "entry"
                    };
                    w.exec(&format!("UPDATE space_connection_tools SET hash = repeat('0', 64) WHERE name = '{tool}'")).await;
                }
                "released for reading" => {
                    w.exec("UPDATE space_connection_tools SET mode = 'read', check_tool = NULL, check_arguments = NULL WHERE name = 'update'").await;
                }
                "removed" => {
                    w.exec(&format!(
                        "DELETE FROM workspace_members WHERE user_id = '{cora}'"
                    ))
                    .await;
                    back = format!(
                        "INSERT INTO workspace_members (workspace_id, user_id, role) VALUES ('{SPACE}', '{cora}', 'commenter')"
                    );
                }
                "downgraded" => {
                    w.exec(&member("SET role = 'viewer'")).await;
                    back = member("SET role = 'commenter'");
                }
                "deactivated" => {
                    w.exec(&format!(
                        "UPDATE users SET is_active = false WHERE id = '{cora}'"
                    ))
                    .await;
                    back = format!("UPDATE users SET is_active = true WHERE id = '{cora}'");
                }
                "lower level" => {
                    let lower = Some(json!({"protectionLevel": 1}));
                    w.ok("olga", "PATCH", &plants, lower).await;
                    back = "UPDATE space_connections SET protection_level = 2".to_owned();
                }
                _ => drop(
                    fake.entries
                        .lock()
                        .unwrap()
                        .insert(1, format!("{approved}")),
                ),
            }
            if approved {
                w.pause(&plants, false).await;
            } else {
                let (status, answer) = w.decide("olga", &change, "approve").await;
                // The entry is read when it runs.
                let expected = if case == "entry" { 200 } else { 409 };
                assert_eq!(status, expected, "{case}: {answer}");
            }
            let stopped = w.until(&change, "stopped").await;
            assert!(stopped["stateReason"].is_string(), "{case}");
            assert_eq!(stopped["calls"][0]["state"], "pending", "{case}");
            assert!(fake.updates().is_empty(), "{case}, approved: {approved}");
            if !back.is_empty() {
                w.exec(&back).await;
            }
            w.release(&plants, "entry").await;
            w.release_update(&plants).await;
        }
    }

    // The server itself changes a tool: nobody has looked at that.
    let change = w.propose("cora", &[(1, "new")]).await;
    describe(7, "Updates and deletes");
    w.approve(&change).await;
    let stopped = w.until(&change, "stopped").await;
    assert!(
        stopped["stateReason"]
            .as_str()
            .unwrap()
            .contains("no longer the version that was released"),
        "{stopped}"
    );
    w.release_update(&plants).await;

    // Whoever approved it may no longer do so.
    let ed = id_of("ed");
    let change = w.propose("cora", &[(1, "new")]).await;
    w.pause(&plants, true).await;
    assert_eq!(w.decide("ed", &change, "approve").await.0, 200);
    w.exec(&format!(
        "UPDATE workspace_members SET role = 'commenter' WHERE user_id = '{ed}'"
    ))
    .await;
    w.pause(&plants, false).await;
    let stopped = w.until(&change, "stopped").await;
    assert!(
        stopped["stateReason"]
            .as_str()
            .unwrap()
            .contains("no longer an owner or editor")
    );

    // Too late, before and after the approval.
    let change = w.propose("cora", &[(1, "new")]).await;
    let soon = json!({"changeTtlHours": 1});
    assert_eq!(
        w.ok("olga", "PATCH", &plants, Some(soon)).await["changeTtlHours"],
        1
    );
    w.pause(&plants, true).await;
    w.approve(&change).await;
    w.exec("ALTER TABLE space_changes DISABLE TRIGGER space_changes_guard")
        .await;
    w.exec("UPDATE space_changes SET decided_at = now() - interval '61 minutes' WHERE state = 'approved'").await;
    runner::tick(&w.state).await;
    assert_eq!(w.change(&change).await["state"], "stopped");
    w.pause(&plants, false).await;
    let late = [
        w.propose("cora", &[(1, "new")]).await,
        w.propose("cora", &[(2, "new")]).await,
    ];
    w.exec("UPDATE space_changes SET expires_at = now() WHERE state = 'waiting'")
        .await;
    let (status, answer) = w.decide("olga", &late[0], "approve").await;
    assert_eq!((status, &answer["code"]), (409, &json!("expired")));
    runner::tick(&w.state).await;
    for change in &late {
        assert_eq!(w.change(change).await["state"], "expired");
    }

    // What is stored is not what was proposed.
    let change = w.propose("cora", &[(1, "new")]).await;
    w.exec("ALTER TABLE space_change_calls DISABLE TRIGGER space_change_calls_guard")
        .await;
    w.exec("UPDATE space_change_calls SET arguments = '{\"id\":1,\"text\":\"other\"}' WHERE state = 'pending'").await;
    let (status, answer) = w.decide("olga", &change, "approve").await;
    assert_eq!(
        (status, &answer["code"]),
        (409, &json!("cannot_run")),
        "{answer}"
    );

    // Another login, or no connection: what waits ends at once.
    let waiting = w.propose("cora", &[(1, "new")]).await;
    let again = Some(json!({"endpoint": fake.endpoint()}));
    w.ok("ada", "PUT", &format!("{plants}/endpoint"), again)
        .await;
    let stopped = w.change(&waiting).await;
    assert_eq!(stopped["state"], "stopped");
    assert!(
        stopped["stateReason"]
            .as_str()
            .unwrap()
            .contains("set up again")
    );
    let waiting = w.propose("cora", &[(1, "new")]).await;
    w.ok("olga", "DELETE", &plants, None).await;
    let stopped = w.change(&waiting).await;
    assert_eq!(stopped["state"], "stopped");
    assert!(
        stopped["stateReason"]
            .as_str()
            .unwrap()
            .contains("was removed")
    );
    // The one that was approved for the first login, had it been missed.
    let plants = w.plants(&fake).await;
    let missed = w.propose("cora", &[(1, "new")]).await;
    w.exec("UPDATE space_connections SET endpoint_revision = 2")
        .await;
    assert_eq!(w.decide("olga", &missed, "approve").await.0, 409);

    let waiting = w.propose("cora", &[(1, "new")]).await;
    w.pause(&plants, true).await;
    let approved = w.propose_paused_out(&waiting).await;
    w.ok("ada", "POST", &format!("{SPACE}/archive"), None).await;
    assert_eq!(w.change(&approved).await["state"], "stopped");
    assert!(fake.updates().is_empty());
    w.end().await;
}

impl World {
    /// Approves `change` while its connection is paused, so that it waits.
    async fn propose_paused_out(&self, change: &str) -> String {
        self.approve(change).await;
        assert_eq!(self.change(change).await["state"], "approved");
        change.to_owned()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_second_change_of_an_entry_is_stopped() {
    let w = World::new().await;
    let fake = Fake::start().await;
    w.plants(&fake).await;
    let first = w.propose("ed", &[(1, "wet")]).await;
    let second = w.propose("cora", &[(1, "dry")]).await;
    let other = w.propose("cora", &[(2, "dry")]).await;
    let held = fake.calling.open.write().await;
    w.approve(&first).await;
    fake.calling.reached.notified().await;
    w.approve(&second).await;
    w.approve(&other).await;
    // One at a time: the others wait although they are approved.
    runner::tick(&w.state).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(fake.updates().len(), 1);
    assert_eq!(w.change(&first).await["state"], "running");
    assert_eq!(w.change(&other).await["state"], "approved");
    drop(held);
    w.until(&first, "done").await;
    let stopped = w.until(&second, "stopped").await;
    assert!(
        stopped["stateReason"]
            .as_str()
            .unwrap()
            .contains("was changed after"),
        "{stopped}"
    );
    w.until(&other, "done").await;
    assert_eq!(
        fake.updates(),
        [(1, "wet".to_owned()), (2, "dry".to_owned())]
    );
    w.end().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_the_system_refuses_ends_the_change_there() {
    let w = World::new().await;
    let fake = Fake::start().await;
    w.plants(&fake).await;
    for (text, answered) in [("wrong", "answer of update"), ("refused", "no such entry")] {
        let change = w
            .propose("ed", &[(1, "first"), (2, text), (3, "third")])
            .await;
        w.approve(&change).await;
        let failed = w.until(&change, "failed").await;
        let states: Vec<&Value> = failed["calls"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| &c["state"])
            .collect();
        assert_eq!(states, ["done", "failed", "pending"]);
        let said = failed["calls"][1]["result"].as_str().unwrap();
        assert!(said.contains(answered), "{said}");
        // Whoever decides about the same once more is told.
        let again = w.propose("ed", &[(2, text)]).await;
        let first = w.change(&change).await["number"].clone();
        assert_eq!(w.change(&again).await["madeBefore"], json!([first]));
    }
    assert!(fake.entry(3).is_none());
    w.end().await;
}

/// The call has arrived and changed the entry, but the answer does not say so.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_error_on_the_way_back_is_unclear() {
    let w = World::new().await;
    let fake = Fake::start().await;
    w.plants(&fake).await;
    for (id, text) in (1..).zip(["gateway", "internal", "down", "cut"]) {
        let change = w.propose("cora", &[(id, text), (id + 10, "next")]).await;
        w.approve(&change).await;
        let unclear = w.until(&change, "unclear").await;
        assert_eq!(unclear["calls"][0]["state"], "unclear", "{text}");
        assert_eq!(unclear["calls"][1]["state"], "pending", "{text}");
        assert_eq!(fake.entry(id).as_deref(), Some(text));
        assert_eq!(fake.updates().len(), usize::try_from(id).unwrap(), "{text}");
        let seen = Some(json!({"happened": true}));
        w.ok("olga", "POST", &format!("{change}/resolve"), seen)
            .await;
    }
    w.end().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unclear_change_is_never_sent_again() {
    let w = World::new().await;
    let fake = Fake::start().await;
    let plants = w.plants(&fake).await;
    let short = Some(json!({"callTimeoutSeconds": 5}));
    w.ok("olga", "PATCH", &plants, short).await;
    let change = w.propose("cora", &[(1, "wet"), (2, "wet")]).await;
    let next = w.propose("cora", &[(3, "wet")]).await;
    let held = fake.calling.open.write().await;
    w.approve(&change).await;
    w.approve(&next).await;
    let unclear = w.until(&change, "unclear").await;
    drop(held);
    assert_eq!(unclear["calls"][0]["state"], "unclear");
    assert_eq!(unclear["calls"][1]["state"], "pending");
    for who in ["ada", "olga", "ed", "cora"] {
        assert!(
            w.told(who).await.iter().any(|t| t.contains("unclear")),
            "{who}"
        );
    }

    // Nothing moves until somebody has looked.
    runner::tick(&w.state).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(fake.updates().len(), 1);
    assert_eq!(w.change(&next).await["state"], "approved");
    let resolve = format!("{change}/resolve");
    let note = || Some(json!({"happened": true, "note": "It is in the list"}));
    for who in ["cora", "vic"] {
        assert_eq!(w.send(who, "POST", &resolve, note()).await.0, 403, "{who}");
    }
    let before = news(&w.db, id_of("cora"), &session_of("cora")).await;
    let cleared = w.ok("ed", "POST", &resolve, note()).await;
    assert_eq!(
        (&cleared["happened"], &cleared["state"]),
        (&json!(true), &json!("unclear"))
    );
    assert_eq!(cleared["resolvedBy"]["name"], "ed");
    // Whoever proposed it learns what was noted, also if their agent has said
    // meanwhile that it is unclear.
    let session = session_of("cora");
    assert!(before.text.contains("#1 in \"Plants\": unclear"));
    before.told(&w.db).await;
    let after = news(&w.db, id_of("cora"), &session).await;
    assert!(
        after.text.contains("noted that it was done"),
        "{}",
        after.text
    );
    after.told(&w.db).await;
    assert_eq!(news(&w.db, id_of("cora"), &session).await.text, "");
    let told = w.told("cora").await;
    assert!(told.contains(&"Change #1 was done".to_owned()), "{told:?}");
    assert_eq!(w.send("ed", "POST", &resolve, note()).await.0, 409);
    w.until(&next, "done").await;
    assert_eq!(
        fake.updates(),
        [(1, "wet".to_owned()), (3, "wet".to_owned())]
    );
    w.end().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_run_that_was_cut_off_goes_on_or_is_unclear() {
    let w = World::new().await;
    let fake = Fake::start().await;
    let plants = w.plants(&fake).await;
    // As an earlier process left them. Nothing was sent: it starts again.
    let left = async |id: i64, lease: &str| {
        let change = w.propose("cora", &[(id, "wet")]).await;
        w.pause(&plants, true).await;
        w.approve(&change).await;
        w.exec(&format!(
            "UPDATE space_changes SET state = 'running', lease = gen_random_uuid(), lease_until = now() + interval '{lease}' WHERE id = '{}'",
            id_in(&change)
        ))
        .await;
        w.pause(&plants, false).await;
        change
    };
    let change = left(1, "-1 second").await;
    runner::tick(&w.state).await;
    w.until(&change, "done").await;
    assert_eq!(fake.updates().len(), 1);

    // It may have been sent.
    let change = left(2, "1 minute").await;
    w.exec(&format!(
        "UPDATE space_change_calls SET state = 'started' WHERE change_id = '{}'",
        id_in(&change)
    ))
    .await;
    runner::tick(&w.state).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        w.change(&change).await["state"],
        "running",
        "another process has it"
    );
    w.exec("UPDATE space_changes SET lease_until = now() - interval '1 second' WHERE state = 'running'").await;
    runner::tick(&w.state).await;
    let unclear = w.until(&change, "unclear").await;
    assert_eq!(unclear["calls"][0]["state"], "unclear");
    assert_eq!(fake.updates().len(), 1);
    let seen = Some(json!({"happened": false}));
    w.ok("olga", "POST", &format!("{change}/resolve"), seen)
        .await;

    // A process that lost its change does not write over that.
    let change = w.propose("cora", &[(3, "wet"), (4, "wet")]).await;
    let held = fake.calling.open.write().await;
    w.approve(&change).await;
    fake.calling.reached.notified().await;
    w.exec("UPDATE space_changes SET lease_until = now() - interval '1 second' WHERE state = 'running'").await;
    runner::tick(&w.state).await;
    w.until(&change, "unclear").await;
    drop(held);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(w.change(&change).await["state"], "unclear");
    assert_eq!(fake.updates().len(), 2, "the second call was not sent");
    w.end().await;
}

/// The connection is paused between two calls: the change waits, and goes on
/// where it was or is stopped there.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_change_that_is_made_in_part_goes_on_or_says_so() {
    let w = World::new().await;
    let fake = Fake::start().await;
    let plants = w.plants(&fake).await;
    let in_part = async |first: i64| {
        let change = w
            .propose("cora", &[(first, "wet"), (first + 1, "wet")])
            .await;
        let answering = fake.calling.open.write().await;
        w.approve(&change).await;
        fake.calling.reached.notified().await;
        let listing = fake.listing.open.write().await;
        let _ = tokio::time::timeout(Duration::ZERO, fake.listing.reached.notified()).await;
        drop(answering);
        fake.listing.reached.notified().await;
        w.pause(&plants, true).await;
        let waits = w.until(&change, "approved").await;
        drop(listing);
        assert_eq!(
            (&waits["callsDone"], &waits["callsTotal"]),
            (&json!(1), &json!(2))
        );
        change
    };
    let change = in_part(1).await;
    w.pause(&plants, false).await;
    w.until(&change, "done").await;
    let both = [(1, "wet".to_owned()), (2, "wet".to_owned())];
    assert_eq!(fake.updates(), both);

    let change = in_part(3).await;
    let stopped = w
        .ok("ed", "POST", &format!("{change}/withdraw"), None)
        .await;
    assert_eq!(stopped["stateReason"], "Stopped by ed after 1 of 2 calls.");
    assert_eq!(fake.updates().len(), 3);
    let told = w.told("cora").await;
    assert!(
        told.contains(&"Change #2 was stopped after 1 of 2 calls".to_owned()),
        "{told:?}"
    );
    let news = news(&w.db, id_of("cora"), &session_of("cora")).await.text;
    assert!(
        news.contains("#2 in \"Plants\": stopped after 1 of 2 calls"),
        "{news}"
    );
    w.end().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_approval_counts_for_an_hour_whatever_happened() {
    let w = World::new().await;
    let fake = Fake::start().await;
    let plants = w.plants(&fake).await;
    w.exec("ALTER TABLE space_changes DISABLE TRIGGER space_changes_guard")
        .await;
    let long_ago = "UPDATE space_changes SET decided_at = now() - interval '3 hours' WHERE state IN ('approved', 'running')";
    let late = async |change: &str| {
        let stopped = w.until(change, "stopped").await;
        let why = stopped["stateReason"].as_str().unwrap();
        assert!(why.contains("More than an hour"), "{why}");
        assert_eq!(stopped["calls"][0]["state"], "pending");
        assert!(fake.updates().is_empty());
    };

    // Its process ended before it sent anything; Octipus is back much later.
    let change = w.propose("cora", &[(1, "wet")]).await;
    w.pause(&plants, true).await;
    w.approve(&change).await;
    w.exec(long_ago).await;
    w.exec("UPDATE space_changes SET state = 'running', lease = gen_random_uuid(), lease_until = now() - interval '1 second'").await;
    w.exec("UPDATE space_connections SET paused_at = NULL")
        .await;
    runner::tick(&w.state).await;
    late(&change).await;

    // Before the first look at all changes, somebody approves another one.
    let old = w.propose("cora", &[(1, "wet")]).await;
    let new = w.propose("cora", &[(1, "dry")]).await;
    w.pause(&plants, true).await;
    w.approve(&old).await;
    w.exec(long_ago).await;
    w.approve(&new).await;
    w.exec("UPDATE space_connections SET paused_at = NULL")
        .await;
    let connection = plants.rsplit('/').next().unwrap();
    runner::drain(&w.state, connection).await;
    assert_eq!(w.change(&old).await["state"], "stopped");
    w.until(&new, "done").await;
    assert_eq!(fake.updates(), [(1, "dry".to_owned())]);
    fake.calls.lock().unwrap().clear();

    // The hour ends while the server is still being asked for its tools.
    let change = w.propose("cora", &[(1, "wet")]).await;
    let held = fake.listing.open.write().await;
    // Not what the proposal left.
    let _ = tokio::time::timeout(Duration::ZERO, fake.listing.reached.notified()).await;
    w.approve(&change).await;
    fake.listing.reached.notified().await;
    w.exec(long_ago).await;
    drop(held);
    late(&change).await;
    w.end().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_change_that_runs_longer_than_its_lease_stays_with_its_process() {
    let w = World::new().await;
    let fake = Fake::start().await;
    w.plants(&fake).await;
    let change = w.propose("cora", &[(1, "wet")]).await;
    let held = fake.calling.open.write().await;
    w.approve(&change).await;
    fake.calling.reached.notified().await;
    tokio::time::sleep(Duration::from_secs(4)).await;
    runner::tick(&w.state).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(w.change(&change).await["state"], "running");
    drop(held);
    w.until(&change, "done").await;
    assert_eq!(fake.updates().len(), 1);
    w.end().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[allow(clippy::too_many_lines)]
async fn a_proposal_can_be_refused_returned_replaced_and_withdrawn() {
    let w = World::new().await;
    let fake = Fake::start().await;
    let plants = w.plants(&fake).await;

    // Nobody asked: a room picks up an earlier question. It reads, only.
    let picked_up = || Turn {
        asked: Asked::PickedUp,
        ..turn("ed", "user")
    };
    let args = json!({"connection": "Plants", "reason": "r",
        "calls": [{"tool": "update", "arguments": {"id": 1, "text": "wet"}}]});
    let entry = json!({"connection": "Plants", "tool": "entry", "arguments": {"id": 1}});
    w.tool_call(picked_up(), "read", entry).await.unwrap();
    let err = w
        .tool_call(picked_up(), "propose", args.clone())
        .await
        .unwrap_err();
    assert!(err.contains("Nobody asked for this answer"), "{err}");
    let nobody = Turn {
        asked: Asked::Nobody,
        ..turn("ed", "user")
    };
    let run = executor(&w.state, nobody).await.unwrap();
    assert!(run("project_connections__propose", args.clone()).is_none());
    // Nor for a role that may not.
    for who in ["vic", "gus"] {
        w.tool_call(turn(who, "user"), "propose", args.clone())
            .await
            .unwrap_err();
    }
    // Nor with content that is better protected than the connection.
    let own = session_of("ada");
    octipus_tools::session_level::SessionLevels::new(w.db.clone(), true).raise(&own, Some(3));
    let err = w
        .tool_call(turn("ada", "user"), "propose", args.clone())
        .await
        .unwrap_err();
    assert!(err.contains("protection level 3"), "{err}");
    for (more, why) in [
        (json!({"calls": []}), "Give 1 to 20 calls"),
        (
            json!({"calls": [{"tool": "update", "arguments": {"id": 1}}]}),
            "do not fit",
        ),
        (
            json!({"calls": [{"tool": "entry", "arguments": {"id": 1}}]}),
            "not released for proposing",
        ),
        (
            json!({"calls": [{"tool": "update", "arguments": []}]}),
            "an object",
        ),
        (json!({"reason": " "}), "Give a reason"),
        (json!({"connection": "Else"}), "no connection"),
        (json!({"replaces": 7}), "cannot be replaced"),
    ] {
        let mut args = args.clone();
        args.as_object_mut()
            .unwrap()
            .extend(more.as_object().unwrap().clone());
        let err = w
            .tool_call(turn("ed", "user"), "propose", args)
            .await
            .unwrap_err();
        assert!(err.contains(why), "{why}: {err}");
    }
    assert_eq!(w.count("space_changes").await, 0);

    // The same once more is refused, also of somebody else.
    let first = w.propose("ed", &[(1, "wet")]).await;
    let err = w.try_propose("cora", &[(1, "wet")]).await.unwrap_err();
    assert!(err.contains("already proposed as change #1"), "{err}");

    // Returned with a comment; the next one says what it replaces.
    let body = json!({"decision": "return", "digest": w.change(&first).await["digest"]});
    let (status, _) = w
        .send("olga", "POST", &format!("{first}/decision"), Some(body))
        .await;
    assert_eq!(status, 400, "a comment is needed");
    assert_eq!(w.decide("olga", &first, "return").await.0, 200);
    let returned = w.change(&first).await;
    assert_eq!(
        (&returned["state"], &returned["comment"]),
        (&json!("returned"), &json!("because"))
    );
    assert_eq!(
        w.told("ed").await,
        ["Change #1 was returned with a comment"]
    );
    let mut again = args.clone();
    again["replaces"] = json!(1);
    let err = w
        .tool_call(turn("cora", "user"), "propose", again.clone())
        .await
        .unwrap_err();
    assert!(err.contains("not one of yours"), "{err}");
    w.tool_call(turn("ed", "user"), "propose", again.clone())
        .await
        .unwrap();
    // One that still waits is withdrawn by its successor.
    again["replaces"] = json!(2);
    again["calls"][0]["arguments"]["text"] = json!("moist");
    w.tool_call(turn("ed", "user"), "propose", again)
        .await
        .unwrap();
    let open = w.ok("ed", "GET", &format!("{SPACE}/changes"), None).await;
    let open = open["changes"].as_array().unwrap();
    assert_eq!((open.len(), &open[0]["number"]), (1, &json!(3)));
    let third = format!("{SPACE}/changes/{}", open[0]["id"].as_str().unwrap());
    assert_eq!(w.change(&third).await["replaces"], 2);

    // Only the requester withdraws; owners and editors can stop what has not begun.
    let withdraw = |path: &str| format!("{path}/withdraw");
    for who in ["olga", "cora"] {
        assert_eq!(
            w.send(who, "POST", &withdraw(&third), None).await.0,
            403,
            "{who}"
        );
    }
    let gone = w.ok("ed", "POST", &withdraw(&third), None).await;
    assert_eq!(gone["state"], "withdrawn");
    assert_eq!(w.decide("olga", &third, "approve").await.0, 409);
    let change = w.propose("cora", &[(1, "wet")]).await;
    w.pause(&plants, true).await;
    w.approve(&change).await;
    assert_eq!(w.send("vic", "POST", &withdraw(&change), None).await.0, 403);
    let stopped = w.ok("ed", "POST", &withdraw(&change), None).await;
    assert_eq!(stopped["state"], "stopped");
    assert!(
        stopped["stateReason"]
            .as_str()
            .unwrap()
            .contains("Stopped by ed")
    );
    w.pause(&plants, false).await;
    let change = w.propose("cora", &[(1, "wet")]).await;
    assert_eq!(w.decide("ed", &change, "reject").await.0, 200);
    assert_eq!(w.decide("olga", &change, "approve").await.0, 409);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(fake.updates().is_empty());

    // A limit for each member.
    w.exec(&format!(
        "INSERT INTO space_changes (workspace_id, number, connection_id, connection_name, endpoint_revision, protection_level, requester_id, session_id, reason, digest, expires_at)
         SELECT workspace_id, 100 + n, id, 'Plants', 1, 2, '{}', gen_random_uuid(), 'r', 'd', now() + interval '1 day' FROM space_connections, generate_series(1, 20) n",
        id_of("cora")
    ))
    .await;
    let err = w.try_propose("cora", &[(9, "wet")]).await.unwrap_err();
    assert!(err.contains("20 changes of this member"), "{err}");
    w.propose("ed", &[(9, "wet")]).await;
    w.end().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_owner_chooses_how_the_entry_is_checked() {
    let w = World::new().await;
    let fake = Fake::start().await;
    let plants = w.connect("Plants", 2, fake.endpoint()).await;
    let hash = w.tool(&plants, "update").await["hash"].clone();
    let tools = format!("{plants}/tools");
    let put = async |mode: &str, check: Value| {
        let body = json!({"name": "update", "mode": mode, "hash": hash, "check": check});
        w.send("olga", "PUT", &tools, Some(body)).await.0
    };
    let by_id = json!({"tool": "entry", "arguments": {"id": "id"}});
    let refused = 400..500;
    assert!(refused.contains(&put("propose", by_id.clone()).await));
    w.release(&plants, "entry").await;
    assert!(refused.contains(&put("read", by_id.clone()).await));
    for wrong in [
        json!({"tool": "entry", "arguments": {}}),
        json!({"tool": "entry", "arguments": {"id": "name"}}),
        json!({"tool": "entry", "arguments": {"name": "id"}}),
        json!({"tool": "entry"}),
        json!({"tool": "get", "arguments": {"id": "id"}}),
        json!("entry"),
    ] {
        assert!(
            refused.contains(&put("propose", wrong.clone()).await),
            "{wrong}"
        );
    }
    assert_eq!(put("propose", by_id.clone()).await, 200);
    let shown = w.tool(&plants, "update").await;
    assert_eq!(
        (&shown["state"], &shown["check"]),
        (&json!("propose"), &by_id)
    );
    // Without one, the change is not checked, and whoever decides is told.
    assert_eq!(put("propose", Value::Null).await, 200);
    let change = w.propose("ed", &[(1, "wet")]).await;
    assert_eq!(w.change(&change).await["calls"][0]["check"], Value::Null);
    w.approve(&change).await;
    w.until(&change, "done").await;
    let again = w.propose("ed", &[(1, "wet")]).await;
    assert_eq!(w.change(&again).await["madeBefore"], json!([1]));
    w.end().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_room_knows_whether_a_member_asked() {
    use crate::routes::rooms::{asked_in, hold, listen_turn};

    let w = World::new().await;
    let made = w
        .send(
            "ed",
            "POST",
            &format!("{SPACE}/rooms"),
            Some(json!({"title": "Garden", "visibility": "space"})),
        )
        .await;
    assert!(made.0 < 300, "{made:?}");
    let room: String = sqlx::query_scalar("SELECT id::text FROM sessions WHERE kind = 'room'")
        .fetch_one(&w.db)
        .await
        .unwrap();
    let question: String = sqlx::query_scalar(
        "INSERT INTO messages (session_id, role, content, author_user_id)
         VALUES ($1::uuid, 'user', 'Was the basil watered?', $2::uuid) RETURNING id::text",
    )
    .bind(&room)
    .bind(id_of("ed"))
    .fetch_one(&w.db)
    .await
    .unwrap();
    hold(&room);
    let queued = listen_turn(&w.state, &room, id_of("ed"), &question).await;
    assert_eq!(queued.ok().flatten(), Some(0));
    assert_eq!(asked_in(&room), [Asked::PickedUp]);
    w.end().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn numbers_are_sent_and_compared_as_they_were_approved() {
    let w = World::new().await;
    let fake = Fake::start().await;
    w.plants(&fake).await;
    let propose = async |id: u64| {
        let args = json!({"connection": "plants", "reason": "r", "calls": [{"tool": "update",
            "arguments": {"id": id, "text": "wet", "most": u64::MAX, "part": 1.0}}]});
        let said = w.tool_call(turn("cora", "user"), "propose", args).await;
        said.unwrap();
        let id: String =
            sqlx::query_scalar("SELECT id::text FROM space_changes ORDER BY number DESC LIMIT 1")
                .fetch_one(&w.db)
                .await
                .unwrap();
        format!("{SPACE}/changes/{id}")
    };
    let exact = r#""arguments":{"id":9007199254740993,"most":18446744073709551615,"part":1.0,"text":"wet"}"#;
    let change = propose(9_007_199_254_740_993).await;
    let shown = w.change(&change).await;
    let shown = shown["calls"][0]["arguments"].as_str().unwrap();
    assert_eq!(
        format!("\"arguments\":{}", shown.replace([' ', '\n'], "")),
        exact
    );
    w.approve(&change).await;
    w.until(&change, "done").await;
    let raw = fake.raw.lock().unwrap().clone();
    assert!(raw.last().unwrap().contains(exact), "{raw:?}");
    // The check asked for the same entry, before and after the approval.
    for read in &raw[..2] {
        assert!(
            read.contains(r#""arguments":{"id":9007199254740993}"#),
            "{read}"
        );
    }

    // An entry whose number changed by one has changed.
    let entry = |n: &str| fake.entries.lock().unwrap().insert(5, n.to_owned());
    entry("9007199254740992");
    let change = propose(5).await;
    entry("9007199254740993");
    w.approve(&change).await;
    let stopped = w.until(&change, "stopped").await;
    let why = stopped["stateReason"].as_str().unwrap();
    assert!(why.contains("was changed after"), "{why}");
    w.end().await;
}

/// Without the module levels are only noted: a change keeps that of the
/// conversation it was prepared in, for whoever switches the module on.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_change_is_as_protected_as_its_conversation() {
    let w = World::with_modules("[]").await;
    let fake = Fake::start().await;
    w.plants(&fake).await;
    w.exec(&format!(
        "UPDATE sessions SET protection_level = 4 WHERE id = '{}'",
        session_of("ed")
    ))
    .await;
    let first = w.propose("ed", &[(1, "wet")]).await;
    let second = w.propose("ed", &[(2, "wet")]).await;
    let shown = w.change(&second).await;
    assert_eq!(shown["protectionLevel"], 4);
    w.approve(&first).await;
    w.until(&first, "done").await;

    // An agent that reads it raises its conversation to the same level.
    let args = json!({"number": 2});
    w.tool_call(turn("olga", "user"), "changes", args)
        .await
        .unwrap();
    assert_eq!(w.level("olga").await, Some(4));

    // With the module it no longer goes to a connection of level 2.
    let digest = shown["digest"].as_str().unwrap();
    let space = (SPACE, id_in(&second));
    let decided = decide(
        &w.db,
        true,
        id_of("olga"),
        space,
        Decision::Approve,
        digest,
        None,
    )
    .await;
    assert!(decided.is_err());
    let stopped = w.change(&second).await;
    assert_eq!(stopped["state"], "stopped");
    let why = stopped["stateReason"].as_str().unwrap();
    assert!(why.contains("level 4") && why.contains("level 2"), "{why}");
    assert_eq!(fake.updates().len(), 1);
    w.end().await;
}

/// What the system answered is as protected as the connection was then.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_answer_keeps_the_level_the_connection_had() {
    let w = World::new().await;
    let fake = Fake::start().await;
    let plants = w.plants(&fake).await;
    let level = async |level: i16| {
        w.ok(
            "olga",
            "PATCH",
            &plants,
            Some(json!({"protectionLevel": level})),
        )
        .await;
    };
    // Raised before it runs, or while the answer is on its way.
    let first = w.propose("cora", &[(1, "wet")]).await;
    let second = w.propose("cora", &[(2, "wet")]).await;
    level(3).await;
    w.approve(&first).await;
    w.until(&first, "done").await;
    let held = fake.calling.open.write().await;
    w.approve(&second).await;
    fake.calling.reached.notified().await;
    level(4).await;
    drop(held);
    w.until(&second, "done").await;
    w.ok("olga", "DELETE", &plants, None).await;
    for (who, number, expected) in [("ed", 1, 3), ("olga", 2, 4)] {
        let args = json!({"number": number});
        let read = w.tool_call(turn(who, "user"), "changes", args).await;
        assert!(read.unwrap().contains("answer of update"));
        assert_eq!(w.level(who).await, Some(expected), "{who}");
    }
    w.end().await;
}

/// An approval that is about to be stored wins over the replacement.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_change_approved_meanwhile_is_not_replaced() {
    let w = World::new().await;
    let fake = Fake::start().await;
    w.plants(&fake).await;
    let first = w.propose("cora", &[(1, "wet")]).await;
    let mut approval = w.db.begin().await.unwrap();
    sqlx::query(
        "UPDATE space_changes SET state = 'approved', decided_at = now(), decided_by = $1::uuid",
    )
    .bind(id_of("olga"))
    .execute(&mut *approval)
    .await
    .unwrap();
    let args = json!({"connection": "Plants", "reason": "r", "replaces": 1,
        "calls": [{"tool": "update", "arguments": {"id": 1, "text": "dry"}}]});
    let (answer, ()) = tokio::join!(w.tool_call(turn("cora", "user"), "propose", args), async {
        let waits = "SELECT count(*) FROM pg_stat_activity WHERE wait_event_type = 'Lock' AND datname = current_database()";
        for _ in 0..200 {
            let waiting: i64 = sqlx::query_scalar(waits).fetch_one(&w.db).await.unwrap();
            if waiting > 0 {
                break;
            }
            tokio::time::sleep(TICK).await;
        }
        approval.commit().await.unwrap();
    });
    let err = answer.unwrap_err();
    assert!(err.contains("cannot be replaced"), "{err}");
    assert_eq!(w.count("space_changes").await, 1);
    assert_eq!(w.change(&first).await["state"], "approved");
    w.end().await;
}

/// Pausing, setting up again or removing a connection ends the wait for an
/// answer. What was sent stays sent: nobody knows whether it was done.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_connection_that_goes_away_during_a_call_leaves_it_unclear() {
    let w = World::new().await;
    let fake = Fake::start().await;
    let second = Fake::start().await;
    for (sent, (method, path, body)) in (1..).zip([
        ("PATCH", "", json!({"paused": true})),
        ("PUT", "/endpoint", json!({"endpoint": second.endpoint()})),
        ("DELETE", "", Value::Null),
    ]) {
        let plants = w.plants(&fake).await;
        let change = w.propose("cora", &[(1, "wet"), (2, "wet")]).await;
        let held = fake.calling.open.write().await;
        w.approve(&change).await;
        fake.calling.reached.notified().await;
        let body = Some(body).filter(|b| !b.is_null());
        w.ok("ada", method, &format!("{plants}{path}"), body).await;
        // The server still holds its answer back.
        let unclear = w.until(&change, "unclear").await;
        assert_eq!(unclear["calls"][0]["state"], "unclear", "{method}");
        assert_eq!(unclear["calls"][1]["state"], "pending", "{method}");
        drop(held);
        runner::tick(&w.state).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(w.change(&change).await["state"], "unclear", "{method}");
        assert_eq!((fake.updates().len(), second.calls()), (sent, 0));
        if method != "DELETE" {
            w.ok("ada", "DELETE", &plants, None).await;
        }
    }
    w.end().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_space_can_be_deleted_while_a_change_runs() {
    let w = World::new().await;
    let fake = Fake::start().await;
    w.plants(&fake).await;
    let change = w.propose("cora", &[(1, "wet"), (2, "wet")]).await;
    let held = fake.calling.open.write().await;
    w.approve(&change).await;
    fake.calling.reached.notified().await;
    w.exec("UPDATE workspaces SET archived_at = now() - interval '30 days' WHERE slug = 'team'")
        .await;
    let gone = w.ok("ada", "DELETE", SPACE, None).await;
    assert_eq!(gone["deleted"]["space_changes"], 1, "{gone}");
    assert_eq!(gone["deleted"]["space_change_calls"], 2, "{gone}");
    drop(held);
    // Its run ends without a trace, and without the second call.
    tokio::time::sleep(Duration::from_millis(500)).await;
    runner::tick(&w.state).await;
    assert_eq!(fake.updates().len(), 1);
    for table in ["space_changes", "space_change_calls"] {
        assert_eq!(w.count(table).await, 0, "{table}");
    }
    w.end().await;
}

/// An administrator who acts as an owner sees changes, but decides nothing in
/// the owner's name.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn nobody_decides_in_the_name_of_somebody_else() {
    let w = World::new().await;
    let fake = Fake::start().await;
    w.plants(&fake).await;
    let change = w.propose("cora", &[(1, "wet")]).await;
    let digest = w.change(&change).await["digest"].clone();
    w.exec(&format!(
        "INSERT INTO impersonation_sessions (actor_user_id, target_user_id, actor_session_hash, expires_at)
         VALUES ('{}', '{}', '{}', now() + interval '1 hour')",
        id_of("adam"),
        id_of("olga"),
        octipus_security::crypto::sha256_hex(b"adam")
    ))
    .await;
    assert_eq!(w.ok("adam", "GET", &change, None).await["state"], "waiting");
    for (action, body) in [
        (
            "decision",
            Some(json!({"decision": "approve", "digest": digest})),
        ),
        ("withdraw", None),
        ("resolve", Some(json!({"happened": true}))),
    ] {
        let path = format!("{change}/{action}");
        let (status, answer) = w.send("adam", "POST", &path, body).await;
        assert_eq!(status, 403, "{action}: {answer}");
        assert_eq!(answer["code"], "in_person_required", "{action}");
    }
    assert_eq!(w.change(&change).await["state"], "waiting");
    assert!(fake.updates().is_empty());
    w.end().await;
}

/// Octipus ended after the last answer and before the change was noted as
/// done. It is done, whatever became of the connection or the approval.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_change_whose_calls_are_all_done_ends_as_done() {
    let w = World::new().await;
    let fake = Fake::start().await;
    w.exec("ALTER TABLE space_changes DISABLE TRIGGER space_changes_guard")
        .await;
    for then in ["nothing", "paused", "removed"] {
        let plants = w.plants(&fake).await;
        let change = w.propose("cora", &[(1, "wet"), (2, "wet")]).await;
        w.pause(&plants, true).await;
        w.approve(&change).await;
        let id = id_in(&change);
        for state in ["started", "done"] {
            w.exec(&format!(
                "UPDATE space_change_calls SET state = '{state}' WHERE change_id = '{id}'"
            ))
            .await;
        }
        w.exec(&format!(
            "UPDATE space_changes SET state = 'running', lease = gen_random_uuid(), lease_until = now() - interval '2 hours',
               decided_at = now() - interval '3 hours' WHERE id = '{id}'"
        ))
        .await;
        match then {
            "nothing" => {
                w.exec("UPDATE space_connections SET paused_at = NULL")
                    .await;
            }
            "removed" => {
                w.ok("olga", "DELETE", &plants, None).await;
            }
            _ => {}
        }
        runner::tick(&w.state).await;
        let done = w.until(&change, "done").await;
        assert_eq!(done["callsDone"], 2, "{then}");
        assert_eq!(done["stateReason"], Value::Null, "{then}");
        let told = w.told("cora").await;
        let title = format!("Change #{} is done", done["number"]);
        assert!(told.contains(&title), "{then}: {told:?}");
        if then != "removed" {
            w.ok("olga", "DELETE", &plants, None).await;
        }
    }
    assert!(fake.updates().is_empty());
    w.end().await;
}

/// A number with and without a point is the same call for the warning and for
/// a second proposal; what is stored and sent is what was given.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_same_number_written_differently_is_the_same_call() {
    let w = World::new().await;
    let fake = Fake::start().await;
    w.plants(&fake).await;
    let propose = async |id: Value| {
        let calls = json!([{"tool": "update", "arguments": {"id": id, "text": "wet"}}]);
        let args = json!({"connection": "plants", "reason": "r", "calls": calls});
        w.tool_call(turn("cora", "user"), "propose", args).await
    };
    let first = w.propose("cora", &[(1, "wet")]).await;
    let err = propose(json!(1.0)).await.unwrap_err();
    assert!(err.contains("already proposed as change #1"), "{err}");
    w.approve(&first).await;
    w.until(&first, "done").await;
    propose(json!(1.0)).await.unwrap();
    let id: String = sqlx::query_scalar("SELECT id::text FROM space_changes WHERE number = 2")
        .fetch_one(&w.db)
        .await
        .unwrap();
    let again = w.change(&format!("{SPACE}/changes/{id}")).await;
    assert_eq!(again["madeBefore"], json!([1]));
    let shown = again["calls"][0]["arguments"].as_str().unwrap();
    assert!(shown.contains(r#""id": 1.0"#), "{shown}");
    w.end().await;
}
