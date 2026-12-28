//! Checks of the list of hosted servers, `src/shared/mcp-catalog.json`.
#![allow(clippy::unwrap_used)]

use super::*;

fn entries() -> Vec<Value> {
    serde_json::from_str(include_str!(
        "../../../../../../src/shared/mcp-catalog.json"
    ))
    .unwrap()
}

/// What is wrong with an entry, asked with the code that also signs in.
async fn problem(entry: &Value) -> Option<String> {
    let url = Url::parse(entry["url"].as_str().unwrap()).unwrap();
    let guard = Guard::decided(false);
    let kind = entry["signIn"].as_str().unwrap();
    if matches!(kind, "none" | "optional" | "token") {
        let hello = json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "protocolVersion": "2025-06-18", "capabilities": {},
            "clientInfo": { "name": "octipus", "version": octipus_core::install::version() } } });
        let headers = [
            ("accept", "application/json, text/event-stream"),
            ("content-type", "application/json"),
        ];
        let expected = if kind == "token" { 401 } else { 200 };
        let sent = guard.open("POST", &url, &headers, Some(hello.to_string()));
        match tokio::time::timeout(TIMEOUT, sent).await {
            Ok(Ok(answer)) if answer.status() == expected => {}
            Ok(Ok(answer)) => return Some(format!("answers {}", answer.status())),
            Ok(Err(e)) => return Some(e),
            Err(_) => return Some("no answer in time".into()),
        }
    }
    if matches!(kind, "none" | "token") {
        return None;
    }
    match discover(&guard, &url, false).await {
        Err(e) => Some(e),
        Ok(found) if kind != "client" && found.register.is_none() && !found.client_documents => {
            Some("needs a client ID now".into())
        }
        Ok(_) => None,
    }
}

#[test]
fn the_catalog_is_well_formed() {
    let entries = entries();
    let mut seen = std::collections::HashSet::new();
    for e in &entries {
        let text = |k: &str| e[k].as_str().filter(|t| !t.trim().is_empty()).unwrap();
        for key in ["id", "name", "category", "about"] {
            text(key);
        }
        for key in ["url", "docs"] {
            assert_eq!(Url::parse(text(key)).unwrap().scheme(), "https", "{e}");
        }
        assert!(
            ["oauth", "client", "token", "optional", "none"].contains(&text("signIn")),
            "{e}"
        );
        assert!(!strings(&e["prompts"]).is_empty(), "{e}");
        assert!(seen.insert(text("id")) && seen.insert(text("url")), "{e}");
    }
}

/// Run every week by `.github/workflows/mcp-catalog.yml`. It asks each vendor
/// for its public metadata and registers nothing.
#[tokio::test]
#[ignore = "asks the vendors over the internet"]
async fn the_catalog_answers() {
    let checks = entries().into_iter().map(|entry| async move {
        let mut found = problem(&entry).await;
        if found.is_some() {
            tokio::time::sleep(Duration::from_secs(15)).await;
            found = problem(&entry).await;
        }
        found.map(|why| format!("{}: {why}", entry["url"]))
    });
    let problems: Vec<String> = futures_util::future::join_all(checks)
        .await
        .into_iter()
        .flatten()
        .collect();
    assert!(problems.is_empty(), "\n{}\n", problems.join("\n"));
}
