//! The example provider plugin (`rust/plugins/example-provider`), built to
//! WebAssembly, installed with consent and run by the real host against a
//! fake model service, on a real Postgres (Docker, label
//! `octipus-rust-test=1`, removed on drop): it answers only where bound, is
//! never the chat's own agent nor picked by itself, and protected content
//! does not reach it.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::too_many_lines)]

#[path = "../../tests/common/mod.rs"]
#[allow(clippy::duplicate_mod)]
mod common;

use std::net::{IpAddr, Ipv4Addr};
use std::sync::{Arc, Mutex};

use axum::body::Bytes;
use axum::extract::{Path as UrlPath, State};
use axum::http::{HeaderMap, header};
use octipus_agent::ChatModel as _;
use octipus_models::content::Content;
use octipus_models::registry::ModelRegistry;
use octipus_models::resolve::{Requester, resolve_by_name};
use octipus_models::{Completion, Message, Request, ToolSpec};
use octipus_plugins::service::{Change, ConsentRequest, InstallOptions, required_consent_ids};
use serde_json::{Map, Value, json};
use sqlx::{AssertSqlSafe, PgPool};

use super::*;
use crate::agent_host::{KeyedProvider, root_row};
use crate::pipeline::{Principal, Reply, User};
use crate::routes::{models, topics};

const ADMIN: &str = "11111111-1111-4111-8111-111111111111";
const HOST: &str = "llm.example.test";
const MODEL: &str = "plugin/example-provider/example-large";

/// What the fake model service received: the `authorization` header and body.
type Seen = Arc<Mutex<Vec<(String, Value)>>>;

/// A service that always asks for the tool `add`.
async fn fake_service() -> (u16, Seen) {
    let seen = Seen::default();
    let log = Arc::clone(&seen);
    let app = axum::Router::new().route(
        "/v1/generate",
        axum::routing::post(move |headers: HeaderMap, body: Bytes| {
            let log = Arc::clone(&log);
            async move {
                let auth = headers
                    .get(header::AUTHORIZATION)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or_default()
                    .to_owned();
                log.lock()
                    .unwrap()
                    .push((auth, serde_json::from_slice(&body).unwrap()));
                axum::Json(json!({
                    "output": { "calls": [{ "callId": "k1", "function": "add", "input": { "a": 2, "b": 3 } }] },
                    "tokens": { "in": 11, "out": 4 },
                }))
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (port, seen)
}

struct Rig {
    _pg: common::Pg,
    _dirs: [tempfile::TempDir; 2],
    db: PgPool,
    state: Arc<AppState>,
    runtime: Arc<PluginRuntime>,
    seen: Seen,
    items: Vec<Value>,
}

/// The example plugin installed, enabled and synced; its manifest's host is
/// the fake service, and `protection` the manifest's `maxProtection`.
async fn rig(protection: Option<u8>) -> Rig {
    let (pg, _url, db) = common::start_pg().await;
    sqlx::raw_sql(AssertSqlSafe(format!(
        "INSERT INTO users (id, username, email, is_admin) VALUES ('{ADMIN}', 'admin', 'a@example.test', true);
         INSERT INTO settings (key, value, value_type, category)
         VALUES ('modules.enabled', '[\"protection\"]', 'json', 'test');"
    )))
    .execute(&db)
    .await
    .unwrap();
    let env = octipus_core::config::Env::from([(
        "MASTER_KEY".to_owned(),
        "provider-test-master-key-0123456789abcdef".to_owned(),
    )]);
    let state = Arc::new(
        AppState::new(None, None)
            .unwrap()
            .with_native(Native::new(db.clone(), env)),
    );
    let (port, seen) = fake_service().await;

    // The example's own manifest and component, its host the fake one's.
    let example =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../plugins/example-provider");
    let wasm = octipus_plugins::build::build(
        &example,
        "example-provider",
        &octipus_plugins::build::default_target_dir(),
    )
    .unwrap_or_else(|e| panic!("{e}"));
    let package = tempfile::tempdir().unwrap();
    let mut manifest: Value =
        serde_json::from_slice(&std::fs::read(example.join("octipus-plugin.json")).unwrap())
            .unwrap();
    manifest["network"] = json!([format!("{HOST}:{port}")]);
    if let Some(level) = protection {
        manifest["maxProtection"] = json!(level);
    }
    std::fs::write(
        package.path().join("octipus-plugin.json"),
        manifest.to_string(),
    )
    .unwrap();
    std::fs::copy(wasm, package.path().join("example-provider.wasm")).unwrap();

    let workspace = tempfile::tempdir().unwrap();
    let servers = Arc::new(
        PluginServers::new(RegistryConfig {
            host_api: None,
            launcher: None,
            socket_parent: Some(workspace.path().join("plugin-run")),
            // The declared test host is this machine, and counts as public.
            proxy: ProxyOptions {
                decide: Arc::new(|_| None),
                resolve: Arc::new(|_| {
                    Box::pin(async { Ok(vec![IpAddr::V4(Ipv4Addr::LOCALHOST)]) })
                }),
                is_private: |_| false,
            },
            limits: Limits::default(),
            binder: Arc::new(ApiBinder { db: db.clone() }),
        })
        .unwrap(),
    );
    let cfg = PluginConfig {
        workspace_root: workspace.path().to_path_buf(),
        bundled_root: None,
        require_signature: false,
        trusted_publishers: Vec::new(),
        revoked_keys: Vec::new(),
        sandbox: SandboxHost {
            required: false,
            runner: None,
            unavailable: None,
        },
        extensions_dir: None,
    };
    let svc = Arc::new(PluginPackages::new(
        db.clone(),
        cfg,
        RegistryHost {
            servers: Arc::clone(&servers),
            trust: Trust::new(db.clone()),
        },
        ApiVault {
            state: Arc::downgrade(&state),
        },
    ));
    let runtime = Arc::new(PluginRuntime { svc, servers });
    assert!(state.plugin_runtime.set(Arc::clone(&runtime)).is_ok());

    let area = workspace.path().join("plugin-previews").join("p1");
    let staged = runtime
        .svc
        .stage_preview(
            package.path(),
            ADMIN,
            &InstallOptions::default(),
            &area,
            Vec::new(),
            None,
        )
        .await
        .unwrap();
    let mut consent = ConsentRequest {
        content_hash: staged.content_hash.clone(),
        accepted: required_consent_ids(&staged.items),
        enable: true,
        settings: Some(json!({ "base_url": format!("http://{HOST}:{port}") })),
        secrets: Map::from_iter([("EXAMPLE_API_KEY".to_owned(), json!("sk-test"))]),
    };
    runtime.svc.check_staged(&staged, &mut consent).unwrap();
    runtime
        .svc
        .install_staged(&staged, consent, ADMIN, "p1")
        .await
        .unwrap();
    runtime.servers.sync_with(&runtime.svc).await.unwrap();
    Rig {
        _pg: pg,
        _dirs: [package, workspace],
        db,
        state,
        runtime,
        seen,
        items: staged.items,
    }
}

impl Rig {
    fn registry(&self) -> ModelRegistry {
        ModelRegistry::new(self.db.clone())
    }

    fn hits(&self) -> usize {
        self.seen.lock().unwrap().len()
    }

    async fn ask(&self, session: Option<&str>, text: &str) -> Result<Completion, String> {
        let row = self.registry().get_model_any_state_of_plugin(MODEL).await;
        let request = Request {
            model: MODEL.into(),
            messages: vec![Message::user(text)],
            tools: vec![ToolSpec {
                name: "add".into(),
                description: "Add".into(),
                parameters: json!({ "type": "object" }),
                strict: false,
            }],
            session_id: session.map(str::to_owned),
            ..Request::default()
        };
        KeyedProvider::new(&self.state, row, Content::unprotected())
            .complete(&request)
            .await
            .map_err(|e| e.message)
    }

    async fn bind(&self, topic: &str, body: Value) -> Reply {
        topics::set_binding(
            State(Arc::clone(&self.state)),
            axum::Extension(admin()),
            UrlPath(topic.to_owned()),
            Bytes::from(body.to_string()),
        )
        .await
        .unwrap()
    }

    /// An admin's data access approval of the package at `level`.
    async fn approve(
        &self,
        level: u8,
    ) -> Result<axum::response::Response, crate::pipeline::Failure> {
        let hash: String = sqlx::query_scalar(
            "SELECT content_hash FROM plugin_packages WHERE name = 'example-provider'",
        )
        .fetch_one(&self.db)
        .await
        .unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(header::AUTHORIZATION, "Bearer t".parse().unwrap());
        crate::routes::plugin_pages::test_approve(
            State(Arc::clone(&self.state)),
            axum::Extension(admin()),
            UrlPath(std::collections::HashMap::from([(
                "name".to_owned(),
                "example-provider".to_owned(),
            )])),
            axum::http::Method::PUT,
            headers,
            Bytes::from(
                json!({ "contentHash": hash, "level": level, "connections": [] }).to_string(),
            ),
        )
        .await
    }

    async fn session(&self, level: i32) -> String {
        let id = uuid::Uuid::new_v4().to_string();
        sqlx::query(
            "INSERT INTO sessions (id, user_id, channel_type, channel_id, protection_level)
             VALUES ($1::uuid, $2::uuid, 'api', $1, $3)",
        )
        .bind(&id)
        .bind(ADMIN)
        .bind(level)
        .execute(&self.db)
        .await
        .unwrap();
        id
    }
}

/// The row as stored, which no choosing lookup returns.
trait PluginRow {
    async fn get_model_any_state_of_plugin(
        &self,
        name: &str,
    ) -> octipus_models::registry::ModelConfigRow;
}

impl PluginRow for ModelRegistry {
    async fn get_model_any_state_of_plugin(
        &self,
        name: &str,
    ) -> octipus_models::registry::ModelConfigRow {
        self.get_all_models_include_disabled()
            .await
            .unwrap()
            .into_iter()
            .find(|m| m.name == name)
            .expect("the plugin model row")
    }
}

fn admin() -> Principal {
    Principal {
        user: Some(User {
            id: ADMIN.into(),
            username: "admin".into(),
            is_admin: true,
            scopes: Vec::new(),
            credential: crate::pipeline::Credential::Session { user_agent: None },
            actor_user_id: None,
        }),
        workspace: None,
    }
}

fn who() -> Requester<'static> {
    Requester {
        user_id: Some(ADMIN),
        in_space: false,
        space_role: None,
        sponsor: None,
        workspace: None,
        role: None,
    }
}

#[tokio::test]
async fn a_plugin_model_answers_only_where_it_is_bound() {
    let rig = rig(None).await;
    let registry = rig.registry();

    // The consent screen says what it provides and where conversations go.
    let item = rig
        .items
        .iter()
        .find(|i| i["id"] == "provider:example")
        .expect("a provider item");
    assert_eq!(item["label"], format!("Provides AI models: {MODEL}"));
    assert!(
        item["detail"]
            .as_str()
            .unwrap()
            .contains(&format!("go to this plugin, and from it to {HOST}:")),
        "{item}"
    );

    let row = registry.get_model_any_state_of_plugin(MODEL).await;
    assert_eq!(row.provider, "plugin");
    assert!(row.is_enabled && !row.is_default && row.supports_tools);
    assert_eq!(row.topic_roles, json!({}));

    // Unbound: no lookup that chooses a model finds it, and it does not run.
    assert!(registry.get_model(MODEL).await.unwrap().is_none());
    assert!(
        registry
            .get_model_by_model_id(MODEL, None)
            .await
            .unwrap()
            .is_none()
    );
    assert!(registry.get_default_model().await.unwrap().is_none());
    assert!(registry.get_all_models().await.unwrap().is_empty());
    assert!(
        registry
            .get_models_for_user(ADMIN)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        registry
            .get_model_visible_to(MODEL, ADMIN)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        registry
            .get_models_by_provider("plugin")
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        resolve_by_name(&registry, &|_| false, who(), ADMIN, MODEL)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        registry
            .get_bound_plugin_model(MODEL)
            .await
            .unwrap()
            .is_none()
    );
    let refused = rig.ask(None, "add").await.unwrap_err();
    assert!(refused.contains("not bound"), "{refused}");
    assert_eq!(rig.hits(), 0);

    // Never a backup, a default, a media lane or everything at once.
    let primary = json!({ "primaryModel": MODEL });
    assert!(
        rig.bind("background", json!({ "backupModel": MODEL }))
            .await
            .is_error()
    );
    assert!(rig.bind("vision", primary.clone()).await.is_error());
    assert!(rig.bind("embedding", primary.clone()).await.is_error());
    let reply = models::set_default(
        State(Arc::clone(&rig.state)),
        axum::Extension(admin()),
        UrlPath(MODEL.into()),
    )
    .await
    .unwrap();
    assert!(reply.is_error(), "{}", reply.body());
    let reply = models::remove(
        State(Arc::clone(&rig.state)),
        axum::Extension(admin()),
        UrlPath(MODEL.into()),
    )
    .await
    .unwrap();
    assert!(reply.is_error(), "{}", reply.body());
    let reply = topics::assign_all(
        State(Arc::clone(&rig.state)),
        axum::Extension(admin()),
        Bytes::from(json!({ "model": MODEL }).to_string()),
    )
    .await
    .unwrap();
    assert!(reply.is_error(), "{}", reply.body());
    let reply = topics::set_config(
        State(Arc::clone(&rig.state)),
        axum::Extension(admin()),
        UrlPath("vision".into()),
        Bytes::from(json!({ "executorModel": MODEL }).to_string()),
    )
    .await
    .unwrap();
    assert!(reply.is_error(), "{}", reply.body());
    // Nor edited, nor registered by hand.
    let reply = models::update(
        State(Arc::clone(&rig.state)),
        axum::Extension(admin()),
        UrlPath(MODEL.into()),
        Bytes::from(json!({ "maxTokens": 1 }).to_string()),
    )
    .await
    .unwrap();
    assert!(reply.is_error(), "{}", reply.body());
    let reply = models::register(
        State(Arc::clone(&rig.state)),
        axum::Extension(admin()),
        Bytes::from(
            json!({ "name": "plugin/x/y", "provider": "plugin", "modelId": "y" }).to_string(),
        ),
    )
    .await
    .unwrap();
    assert!(reply.is_error(), "{}", reply.body());

    // Bound to a lane, it answers there: a tool call through the real host.
    let reply = rig.bind("background", primary.clone()).await;
    assert!(!reply.is_error(), "{}", reply.body());
    let done = rig.ask(None, "add 2 and 3").await.unwrap();
    assert_eq!(done.tool_calls[0].name, "add");
    assert_eq!(done.tool_calls[0].arguments, json!({ "a": 2, "b": 3 }));
    assert_eq!(done.finish_reason, "tool_calls");
    assert_eq!((done.usage.input_tokens, done.usage.output_tokens), (11, 4));
    {
        let seen = rig.seen.lock().unwrap();
        let (auth, body) = &seen[0];
        assert_eq!(auth, "Bearer sk-test");
        assert_eq!(body["model"], "example-large");
        assert_eq!(
            body["turns"],
            json!([{ "speaker": "person", "text": "add 2 and 3" }])
        );
        assert_eq!(body["functions"][0]["name"], "add");
        assert_eq!(body["limit"], 8192);
    }
    let lane = registry.get_model_for_topic("background").await.unwrap();
    assert_eq!(lane.map(|r| r.name).as_deref(), Some(MODEL));
    // Still not by name, and not through the install default.
    assert!(registry.get_model(MODEL).await.unwrap().is_none());
    assert!(registry.get_default_model().await.unwrap().is_none());
    // A backup role written past the routes is not followed either.
    sqlx::query(
        "UPDATE model_config SET topic_roles = '{\"background\":\"primary\",\"build\":\"backup\"}'
         WHERE name = $1",
    )
    .bind(MODEL)
    .execute(&rig.db)
    .await
    .unwrap();
    assert!(
        registry
            .get_backup_model_for_topic("build")
            .await
            .unwrap()
            .is_none()
    );

    // The chat's own agent: the default answers its lane, or nothing does.
    assert!(!rig.bind("everyday", primary.clone()).await.is_error());
    let session = rig.session(1).await;
    let root = async || {
        root_row(
            &rig.state,
            &registry,
            who(),
            ADMIN,
            &session,
            "everyday",
            None,
            None,
        )
        .await
    };
    let refused = root().await.unwrap_err();
    assert!(refused.contains("plugin model"), "{refused}");
    sqlx::query(
        "INSERT INTO model_config (name, provider, model_id, is_default)
         VALUES ('local', 'ollama', 'local', true)",
    )
    .execute(&rig.db)
    .await
    .unwrap();
    assert_eq!(root().await.unwrap().name, "local");
    let row = registry.get_model_any_state_of_plugin(MODEL).await;
    let refused = KeyedProvider::new(&rig.state, row, Content::unprotected())
        .with_cli_turn(None, true)
        .complete(&Request::default())
        .await
        .unwrap_err();
    assert!(
        refused.message.contains("chat's own agent"),
        "{}",
        refused.message
    );
    assert_eq!(rig.hits(), 1);

    // Unbound again: the next request is refused.
    for lane in ["background", "everyday"] {
        assert!(
            !rig.bind(lane, json!({ "primaryModel": null }))
                .await
                .is_error()
        );
    }
    assert!(rig.ask(None, "add").await.is_err());

    // A lane's executor is a binding too.
    let executor = async |name: Value| {
        topics::set_config(
            State(Arc::clone(&rig.state)),
            axum::Extension(admin()),
            UrlPath("build".into()),
            Bytes::from(json!({ "executorModel": name }).to_string()),
        )
        .await
        .unwrap()
    };
    let reply = executor(json!(MODEL)).await;
    assert!(!reply.is_error(), "{}", reply.body());
    assert!(
        registry
            .get_bound_plugin_model(MODEL)
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        resolve_by_name(&registry, &|_| false, who(), ADMIN, MODEL)
            .await
            .unwrap()
            .is_none()
    );
    assert!(!executor(Value::Null).await.is_error());

    // Disabled: the row stays, nothing runs. Uninstalled: the row goes.
    assert!(!rig.bind("background", primary).await.is_error());
    let off = Change {
        enabled: Some(false),
        ..Change::default()
    };
    rig.runtime
        .svc
        .configure("example-provider", &off, ADMIN)
        .await
        .unwrap();
    rig.runtime
        .servers
        .sync_with(&rig.runtime.svc)
        .await
        .unwrap();
    let refused = rig.ask(None, "add").await.unwrap_err();
    assert!(refused.contains("disabled"), "{refused}");
    assert_eq!(rig.hits(), 1);
    rig.runtime
        .svc
        .uninstall("example-provider", ADMIN)
        .await
        .unwrap();
    rig.runtime
        .servers
        .sync_with(&rig.runtime.svc)
        .await
        .unwrap();
    assert!(
        registry
            .get_all_models_include_disabled()
            .await
            .unwrap()
            .iter()
            .all(|m| m.provider != "plugin")
    );
}

const MAIL_ACCOUNT: &str = "3a000000-0000-4000-8000-00000000000a";
const MAIL_MESSAGE: &str = "3a000000-0000-4000-8000-00000000000b";

/// The summary of an Internal mail, on the model the `everyday` lane binds.
async fn summarize_internal_mail(rig: &Rig) -> crate::pipeline::Reply {
    sqlx::raw_sql(AssertSqlSafe(format!(
        "INSERT INTO mail_accounts (id, user_id, label, address, protocol, incoming)
         VALUES ('{MAIL_ACCOUNT}', '{ADMIN}', 'Work', 'owner@example.test', 'imap', '{{}}');
         INSERT INTO mail_messages (id, account_id, user_id, status, protection_level, body_text)
         VALUES ('{MAIL_MESSAGE}', '{MAIL_ACCOUNT}', '{ADMIN}', 'received', 2,
                 'Write to jane.doe@example.com');"
    )))
    .execute(&rig.db)
    .await
    .unwrap();
    assert!(
        !rig.bind("everyday", json!({ "primaryModel": MODEL }))
            .await
            .is_error()
    );
    crate::routes::email::test_imap_summarize(
        State(Arc::clone(&rig.state)),
        axum::Extension(admin()),
        UrlPath(MAIL_MESSAGE.into()),
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn internal_mail_reaches_a_plugin_model_only_within_its_level() {
    let public_only = rig(None).await;
    let reply = summarize_internal_mail(&public_only).await;
    assert!(reply.is_error(), "{}", reply.body());
    assert_eq!(public_only.hits(), 0);
    drop(public_only);

    let internal = rig(Some(2)).await;
    summarize_internal_mail(&internal).await;
    let sent = internal.seen.lock().unwrap()[0].1.to_string();
    assert!(!sent.contains("jane.doe@example.com"), "{sent}");
}

#[tokio::test]
async fn protected_content_does_not_reach_a_plugin_model() {
    // Declared nothing: a package with network sees public content only.
    let rig1 = rig(None).await;
    assert!(
        !rig1
            .bind("background", json!({ "primaryModel": MODEL }))
            .await
            .is_error()
    );
    let public = rig1.session(1).await;
    rig1.ask(Some(&public), "hello").await.unwrap();
    assert_eq!(rig1.hits(), 1);
    for level in [2, 3, 4] {
        let session = rig1.session(level).await;
        let refused = rig1.ask(Some(&session), "secret plan").await.unwrap_err();
        assert!(
            refused.contains(&format!("protection level {level}")),
            "{refused}"
        );
    }
    assert_eq!(rig1.hits(), 1, "nothing protected left");
    drop(rig1);

    // Declared 4: internal content goes as placeholders; 3 and 4 never go.
    let rig4 = rig(Some(4)).await;
    assert!(
        !rig4
            .bind("background", json!({ "primaryModel": MODEL }))
            .await
            .is_error()
    );
    let internal = rig4.session(2).await;
    rig4.ask(Some(&internal), "write to jane.doe@example.com")
        .await
        .unwrap();
    let sent = rig4.seen.lock().unwrap()[0].1.to_string();
    assert!(!sent.contains("jane.doe@example.com"), "{sent}");
    for level in [3, 4] {
        let session = rig4.session(level).await;
        assert!(rig4.ask(Some(&session), "secret plan").await.is_err());
    }
    assert_eq!(rig4.hits(), 1);
    // The setting that opens level 3 to remote models does not open it to a
    // plugin's.
    sqlx::query(
        "INSERT INTO settings (key, value, value_type, category)
         VALUES ('protection.remoteAtLevel3', 'true', 'boolean', 'test')",
    )
    .execute(&rig4.db)
    .await
    .unwrap();
    let open = crate::protection_policy::Policy {
        remote_at_3: true,
        ..crate::protection_policy::Policy::default()
    };
    let row = rig4.registry().get_model_any_state_of_plugin(MODEL).await;
    assert_eq!(open.local_from(&row), 3);
    let session = rig4.session(3).await;
    assert!(rig4.ask(Some(&session), "secret plan").await.is_err());
    assert_eq!(rig4.hits(), 1);
}

#[tokio::test]
async fn an_uninstalled_plugin_model_leaves_no_executor_behind() {
    let rig = rig(None).await;
    let set = async |name: &str| {
        topics::set_config(
            State(Arc::clone(&rig.state)),
            axum::Extension(admin()),
            UrlPath("build".into()),
            Bytes::from(json!({ "executorModel": name }).to_string()),
        )
        .await
        .unwrap()
    };
    // A name no package provides is no binding waiting for one.
    let unknown = set("plugin/example-provider/later").await;
    assert!(unknown.is_error(), "{}", unknown.body());
    let reply = set(MODEL).await;
    assert!(!reply.is_error(), "{}", reply.body());
    rig.runtime
        .svc
        .uninstall("example-provider", ADMIN)
        .await
        .unwrap();
    rig.runtime
        .servers
        .sync_with(&rig.runtime.svc)
        .await
        .unwrap();
    let left: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM topics_config WHERE executor_model LIKE 'plugin/%'",
    )
    .fetch_one(&rig.db)
    .await
    .unwrap();
    assert_eq!(
        left, 0,
        "a later package of the same name would take the lane"
    );
}

#[tokio::test]
async fn the_memory_judge_runs_on_a_bound_plugin_model() {
    use octipus_memory::judge::JudgeModels as _;
    let rig = rig(None).await;
    assert!(
        !rig.bind("background", json!({ "primaryModel": MODEL }))
            .await
            .is_error()
    );
    let judge = crate::meta_tools::Models {
        state: Arc::clone(&rig.state),
        session: rig.session(1).await,
        workspace: None,
    };
    let done = judge
        .complete(octipus_memory::background::BackgroundCall {
            model_config_name: MODEL.into(),
            request_type: "background",
            request: Request {
                model: "example-large".into(),
                messages: vec![Message::user("add 2 and 3")],
                user_id: Some(ADMIN.into()),
                ..Request::default()
            },
        })
        .await;
    assert!(done.is_ok(), "{done:?}");
    assert_eq!(rig.hits(), 1);
}

#[tokio::test]
async fn a_lowered_level_holds_for_the_next_request_and_a_running_agent() {
    let rig = rig(Some(4)).await;
    assert!(
        !rig.bind("background", json!({ "primaryModel": MODEL }))
            .await
            .is_error()
    );
    // The row an agent took before the level changed.
    let held = rig
        .registry()
        .get_bound_plugin_model(MODEL)
        .await
        .unwrap()
        .unwrap();
    let reply = rig.approve(1).await.unwrap();
    assert!(reply.status().is_success(), "{}", reply.status());

    rig.ask(None, "add 2 and 3").await.unwrap();
    assert_eq!(rig.hits(), 1);
    let request = Request {
        model: "example-large".into(),
        messages: vec![Message::user("internal plan")],
        session_id: Some(rig.session(2).await),
        ..Request::default()
    };
    let refused = KeyedProvider::new(&rig.state, held, Content::unprotected())
        .complete(&request)
        .await
        .unwrap_err()
        .message;
    assert!(refused.contains("protection level 2"), "{refused}");
    assert_eq!(rig.hits(), 1);
}

#[tokio::test]
async fn a_plugin_model_is_no_chat_model_and_its_tool_is_no_agent_tool() {
    let rig = rig(None).await;
    assert!(
        !rig.bind("everyday", json!({ "primaryModel": MODEL }))
            .await
            .is_error()
    );
    // The router of a chat message passes the bound lane over.
    let routed = crate::agent_host::route(&rig.db, ADMIN, "hello", None, None).await;
    assert!(!format!("{routed:?}").contains(MODEL), "{routed:?}");
    // The provider tool is the host's to call, never an agent's.
    let refused = rig
        .runtime
        .servers
        .call(
            &rig.runtime.svc,
            &octipus_plugins::registry::server_id("example-provider"),
            "complete",
            &json!({}),
            None,
        )
        .await
        .unwrap_err()
        .to_string();
    assert!(refused.contains("is not a tool"), "{refused}");
    assert_eq!(rig.hits(), 0);
}

#[tokio::test]
async fn an_approval_is_audited_and_resets_what_was_read_though_the_sync_fails() {
    let rig = rig(Some(4)).await;
    // The approval itself leaves the model rows alone; the sync after it cannot.
    sqlx::raw_sql(
        "INSERT INTO kv_store (key, value) VALUES ('plugin-read-level:example-provider:u', '2');
         CREATE FUNCTION no_models() RETURNS trigger LANGUAGE plpgsql
             AS $$ BEGIN RAISE 'models are locked'; END $$;
         CREATE TRIGGER no_models BEFORE DELETE ON model_config
             FOR EACH STATEMENT EXECUTE FUNCTION no_models();",
    )
    .execute(&rig.db)
    .await
    .unwrap();
    let failed = format!("{:?}", rig.approve(1).await.err());
    assert!(failed.contains("models are locked"), "{failed}");
    let left: (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM audit_log WHERE resource_id = 'example-provider'
                    AND details->>'op' = 'data_access_approved'),
                (SELECT count(*) FROM kv_store
                    WHERE key LIKE 'plugin-read-level:example-provider:%')",
    )
    .fetch_one(&rig.db)
    .await
    .unwrap();
    assert_eq!(left, (1, 0), "audit rows, read levels kept");
}
