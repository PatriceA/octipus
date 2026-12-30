//! What an update from a registry changes, on a real Postgres. The index and
//! the bundles are put into the caches, so nothing is downloaded.
#![allow(clippy::unwrap_used)]

#[path = "../../../../tests/common/mod.rs"]
#[allow(clippy::duplicate_mod)]
mod common;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use octipus_core::config::Env;
use octipus_plugins::signing::key_id;
use ring::rand::SystemRandom;
use ring::signature::{Ed25519KeyPair, KeyPair as _};

use super::super::{Collision, Decision, collisions, content_hash, install_import};
use super::*;
use crate::pipeline::Native;
use crate::pipeline::auth::{Credential, Principal, User};

const U: &str = "11111111-1111-4111-8111-0000000000e1";
const WS: &str = "22222222-2222-4222-8222-0000000000e1";
const URL: &str = "https://registry.example/index.json";

struct Registry {
    state: AppState,
    principal: Principal,
    key: Ed25519KeyPair,
    entries: Vec<Value>,
}

impl Registry {
    /// Lists `version` of "helper" with one skill of this `content`.
    async fn list(&mut self, version: &str, content: &str) {
        let public: [u8; 32] = self.key.public_key().as_ref().try_into().unwrap();
        let skills = [json!({
            "name": "Helper", "category": "general", "description": "Helps", "content": content,
            "principles": [], "bestPractices": [], "antiPatterns": [], "frameworks": [],
        })];
        let hash = content_hash(&skills);
        let signed = format!("octipus-skill-bundle-signature/v1\n{hash}");
        let bytes = json!({
            "format": "octipus-skill-bundle", "version": 1, "skills": skills, "contentHash": hash,
            "signature": { "alg": "ed25519", "keyId": key_id(&public),
                "signature": STANDARD.encode(self.key.sign(signed.as_bytes())) },
        })
        .to_string()
        .into_bytes();
        let sha = format!("sha256:{:x}", Sha256::digest(&bytes));
        self.entries.push(json!({
            "name": "helper", "version": version, "description": "Helps", "skills": ["Helper"],
            "publisherKeyId": key_id(&public), "bundleUrl": "https://registry.example/helper.json",
            "contentHash": hash, "bundleSha256": sha,
        }));
        cache_bundle(sha, bytes.into());
        let doc = json!({"format": "octipus-skill-index", "version": 1, "entries": self.entries});
        let index = parse_index(doc.to_string().as_bytes()).unwrap();
        assert_eq!(index.problems, Vec::<String>::new());
        let config = Config {
            name: "example".into(),
            url: URL.into(),
            publishers: vec![],
        };
        let later = Instant::now() + Duration::from_mins(5);
        *index_slot(&config).lock().await = Some((later, Ok(Arc::new(index))));
    }

    async fn import(&self, version: &str) -> Import {
        let request = Request {
            registry: "example".into(),
            name: "helper".into(),
            version: version.into(),
        };
        read(&self.state, U, request)
            .await
            .unwrap()
            .unwrap_or_else(|refusal| panic!("{}", refusal.1))
    }

    /// What the import of "Helper" would replace.
    async fn clash(&self, import: &Import) -> Option<Collision> {
        collisions(&self.state, U, false, import.installed())
            .await
            .unwrap()
            .remove("helper")
    }

    async fn install(&self, import: Import, replace: Option<&str>) -> Value {
        let decision = Decision {
            name: "Helper".into(),
            action: replace.map_or("create", |_| "replace").into(),
            new_name: None,
            skill_id: replace.map(str::to_owned),
        };
        let hash = import.hash.clone();
        install_import(&self.state, &self.principal, import, &hash, &[decision])
            .await
            .unwrap()
            .unwrap_or_else(|refusal| panic!("{}", refusal.1))
    }
}

async fn exec(db: &PgPool, sql: &str) {
    sqlx::raw_sql(sqlx::AssertSqlSafe(sql.to_owned()))
        .execute(db)
        .await
        .unwrap();
}

/// A skill moved to one workspace is still the one its listing installed: an
/// update changes it there. Any other skill of a workspace is no clash.
#[tokio::test]
async fn an_update_changes_the_skill_its_listing_installed_wherever_it_applies() {
    let (_pg, _, db) = common::start_pg().await;
    let pair = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new()).unwrap();
    let key = Ed25519KeyPair::from_pkcs8(pair.as_ref()).unwrap();
    let publishers = json!([{"name": "Pub", "publicKey": STANDARD.encode(key.public_key())}]);
    let registries = json!([{"name": "example", "url": URL, "publishers": ["Pub"]}]);
    exec(
        &db,
        &format!(
            "INSERT INTO users (id, username) VALUES ('{U}', 'owner');
             INSERT INTO workspaces (id, user_id, created_by, slug, name, files_dir, is_default, kind)
               VALUES ('{WS}', '{U}', '{U}', 'default', 'Default', 'default', true, 'personal');
             INSERT INTO skills (id, name, description, content, user_id, workspace_id) VALUES ('mine', 'Helper', 'd', 'MINE', '{U}', '{WS}');
             INSERT INTO settings (key, value, value_type, category) VALUES
               ('plugins.trustedPublishers', '{publishers}', 'json', 'plugins'), ('skills.registries', '{registries}', 'json', 'skills')
             ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value, value_type = EXCLUDED.value_type;"
        ),
    )
    .await;
    let native = Native::new(db.clone(), Env::new());
    let mut registry = Registry {
        state: AppState::new(None, None).unwrap().with_native(native),
        principal: Principal {
            user: Some(User {
                id: U.into(),
                username: "owner".into(),
                is_admin: false,
                scopes: vec![],
                credential: Credential::ApiToken,
                actor_user_id: None,
            }),
            workspace: None,
        },
        key,
        entries: vec![],
    };
    registry.list("1.0.0", "ONE").await;

    // The user's own "Helper" of one workspace stays, and does not stand in
    // the way of a general one.
    let import = registry.import("1.0.0").await;
    assert!(registry.clash(&import).await.is_none());
    let made = registry.install(import, None).await;
    let installed = made["created"][0]["id"].as_str().unwrap().to_owned();
    let of = async |id: &str| -> (String, Option<String>) {
        sqlx::query_as("SELECT content, workspace_id::text FROM skills WHERE id = $1")
            .bind(id)
            .fetch_one(&db)
            .await
            .unwrap()
    };
    assert_eq!(of(&installed).await, ("ONE".into(), None));
    assert_eq!(of("mine").await, ("MINE".into(), Some(WS.into())));

    // Moved, with another general one of the name made since.
    exec(
        &db,
        &format!(
            "DELETE FROM skills WHERE id = 'mine';
             UPDATE skills SET workspace_id = '{WS}' WHERE id = '{installed}';
             INSERT INTO skills (id, name, description, content, user_id) VALUES ('later', 'Helper', 'd', 'LATER', '{U}');"
        ),
    )
    .await;
    registry.list("1.1.0", "TWO").await;
    let update = registry.import("1.1.0").await;
    let clash = registry.clash(&update).await.unwrap();
    assert_eq!(
        (&*clash.id, clash.kind, clash.can_replace),
        (&*installed, "own", true)
    );
    let made = registry.install(update, Some(&installed)).await;
    assert_eq!(made["replaced"][0]["id"], *installed);
    assert_eq!(of(&installed).await, ("TWO".into(), Some(WS.into())));
    assert_eq!(of("later").await, ("LATER".into(), None));
}
