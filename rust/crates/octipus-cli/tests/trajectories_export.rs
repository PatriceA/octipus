//! `octipus trajectories export` through the command the binary runs: a
//! workspace with a plain day, a gzipped day and a trace directory, found
//! with `--dir`, `WORKSPACE_PATH` and the stored `workspace.rootPath`
//! (that one needs Docker).
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "../../octipus-db/tests/common/mod.rs"]
mod common;

use std::io::Write as _;
use std::path::Path;

use clap::Parser;
use octipus_cli::CliCommand;
use octipus_core::config::Env;
use serde_json::{Value, json};

#[derive(Parser)]
struct Cli {
    #[command(subcommand)]
    command: CliCommand,
}

/// `octipus trajectories export <args> --out <out>`: exit code and lines.
async fn export(env: &Env, args: &[&str], out: &Path) -> (i32, Vec<Value>) {
    let line = [
        &["octipus", "trajectories", "export"],
        args,
        &["--out", out.to_str().unwrap()],
    ]
    .concat();
    let code = Cli::parse_from(line)
        .command
        .run(Path::new("/nonexistent"), env)
        .await;
    let text = std::fs::read_to_string(out).unwrap_or_default();
    let lines = text
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    (code, lines)
}

fn record(id: &str, day: &str) -> String {
    let at = format!("{day}T10:00:00.000Z");
    let mut line = json!({
        "schemaVersion": 1, "rootSessionId": id, "userId": "u", "startedAt": at, "endedAt": at,
        "userMessage": "hi", "classification": {"confidence": 0}, "steps": [],
        "finalResponse": "hello", "outcome": "success", "totalTokens": 0, "modelsUsed": [],
        "expertsUsed": [], "piiRedacted": false,
    })
    .to_string();
    line.push('\n');
    line
}

fn workspace(root: &Path) {
    let traces = root.join("trajectories/traces/2026-12-02");
    std::fs::create_dir_all(&traces).unwrap();
    let day = |name: &str| root.join("trajectories").join(name);
    std::fs::write(day("2026-12-02.jsonl"), record("plain", "2026-12-02")).unwrap();
    let mut gz = flate2::write::GzEncoder::new(
        std::fs::File::create(day("2026-12-01.jsonl.gz")).unwrap(),
        flate2::Compression::default(),
    );
    gz.write_all(record("gzipped", "2026-12-01").as_bytes())
        .unwrap();
    gz.finish().unwrap();
    let trace = [
        json!({
            "type": "header", "traceVersion": 1, "rootSessionId": "traced", "agentId": "a",
            "parentAgentId": null, "userId": "u", "workspaceId": null, "channel": null,
            "role": "octipus", "startedAt": "2026-12-02T10:00:00.000Z", "octipusVersion": "1",
            "model": {"name": "m", "modelId": "m-1", "provider": "p", "adapter": null},
        }),
        json!({"type": "tools", "hash": "h", "tools": []}),
        json!({
            "type": "request", "step": 1, "toolsHash": "h", "reset": true,
            "messages": [{"role": "user", "content": "hi"}],
        }),
        json!({
            "type": "response", "step": 1, "content": "hello", "toolCalls": [],
            "finishReason": "stop", "usage": {"inputTokens": 1, "outputTokens": 1}, "latencyMs": 1,
        }),
        json!({
            "type": "footer", "endedAt": "2026-12-02T10:00:01.000Z", "outcome": "success",
            "finalResponse": "hello",
        }),
    ];
    let trace = trace.map(|l| l.to_string()).join("\n");
    std::fs::write(traces.join("traced.a.jsonl"), trace).unwrap();
}

fn ids(lines: &[Value]) -> Vec<&str> {
    lines
        .iter()
        .map(|l| l["meta"]["rootSessionId"].as_str().unwrap())
        .collect()
}

#[tokio::test]
async fn exports_a_workspace_in_every_format() {
    let root = tempfile::tempdir().unwrap();
    workspace(root.path());
    let out = root.path().join("out.jsonl");
    let dir = ["--dir", root.path().to_str().unwrap()];
    let none = Env::default();

    let (code, lines) = export(&none, &dir, &out).await;
    assert_eq!((code, ids(&lines)), (0, vec!["gzipped", "plain"]));
    let (code, lines) = export(&none, &[&dir[..], &["--format", "tools"]].concat(), &out).await;
    assert_eq!((code, ids(&lines)), (0, vec!["traced"]));
    assert_eq!(lines[0]["messages"][1]["content"], "hello");
    let (code, lines) = export(&none, &[&dir[..], &["--format", "rollout"]].concat(), &out).await;
    assert_eq!((code, ids(&lines)), (0, vec!["traced"]));
    assert_eq!(lines[0]["completion"][0]["content"], "hello");

    let env = Env::from([(
        "WORKSPACE_PATH".to_owned(),
        root.path().to_str().unwrap().to_owned(),
    )]);
    let (code, lines) = export(&env, &["--from", "2026-12-02"], &out).await;
    assert_eq!((code, ids(&lines)), (0, vec!["plain"]));
    let (code, _) = export(&none, &["--dir", "/nonexistent"], &out).await;
    assert_eq!(code, 1);
}

#[tokio::test]
async fn the_stored_workspace_root_wins_over_the_variable() {
    let pg = common::Pg::start();
    let mut db = <sqlx::PgConnection as sqlx::Connection>::connect(&pg.url)
        .await
        .unwrap();
    let migrations =
        octipus_db::read_migrations(&common::repo_root().join(octipus_db::MIGRATIONS_DIR)).unwrap();
    octipus_db::migrate(&mut db, &migrations).await.unwrap();

    let (stored, variable) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    workspace(stored.path());
    let out = stored.path().join("out.jsonl");
    let env = Env::from([
        ("DATABASE_URL".to_owned(), pg.url.clone()),
        (
            "WORKSPACE_PATH".to_owned(),
            variable.path().to_str().unwrap().to_owned(),
        ),
    ]);
    // Never set: the variable, which holds no recordings.
    assert_eq!(export(&env, &[], &out).await.0, 1);
    for (value, kind) in [
        (stored.path().to_str().unwrap().to_owned(), "string"),
        (json!(stored.path()).to_string(), "json"),
    ] {
        sqlx::query(
            "INSERT INTO settings (key, value, value_type, category) VALUES ('workspace.rootPath', $1, $2, 'workspace')
             ON CONFLICT (key) DO UPDATE SET value = $1, value_type = $2",
        )
        .bind(value)
        .bind(kind)
        .execute(&mut db)
        .await
        .unwrap();
        let (code, lines) = export(&env, &[], &out).await;
        assert_eq!((code, ids(&lines)), (0, vec!["gzipped", "plain"]), "{kind}");
    }
}
