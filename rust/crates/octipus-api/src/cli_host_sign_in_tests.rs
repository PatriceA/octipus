//! An Antigravity row set to a Gemini API key gets the key saved on the Secrets
//! page. Before, only the server's environment variable reached the CLI.
#![allow(clippy::unwrap_used)]

#[path = "../tests/common/mod.rs"]
#[allow(clippy::duplicate_mod)]
mod common;

use std::collections::HashMap;

use octipus_tools::cli_agent::args::CliSettings;
use octipus_tools::cli_agent::worker::cli_tool_for;

use super::provider_env;
use crate::AppState;
use crate::pipeline::Native;
use crate::routes::vault;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn antigravity_runs_on_the_saved_gemini_key() {
    let (_pg, _, db) = common::start_pg().await;
    let native = Native::new(
        db.clone(),
        HashMap::from([(
            "MASTER_KEY".to_owned(),
            "test-only-master-key-0123456789abcdef".to_owned(),
        )]),
    );
    let keys = native.vault_keys().await.ok().unwrap();
    let state = AppState::new(None, None).unwrap().with_native(native);
    let tool = cli_tool_for("cli/antigravity").unwrap();
    let key = CliSettings {
        inherit_api_keys: Some(true),
        ..CliSettings::default()
    };

    let missing = provider_env(&state, tool, &key).await.unwrap_err();
    assert!(missing.contains("Secrets page"), "{missing}");

    let owner = vault::Owner {
        user: "system",
        scope: "system",
        workspace: None,
    };
    let stored = vault::store(
        &db,
        &keys,
        owner,
        "gemini_api_key",
        "saved-key",
        "api_key",
        None,
        [None, None, None],
        vault::Expiry::Unset,
    )
    .await;
    assert!(stored.is_ok_and(|row| row.is_some()));
    assert_eq!(
        provider_env(&state, tool, &key).await.unwrap(),
        [("GEMINI_API_KEY".to_owned(), "saved-key".to_owned())]
    );

    // The other sign-ins are not given it.
    let cloud = CliSettings {
        sign_in: Some("google-cloud".into()),
        ..key
    };
    for other in [CliSettings::default(), cloud] {
        assert_eq!(provider_env(&state, tool, &other).await.unwrap(), []);
    }
}
