//! Saved operator evaluation reports from the frozen /api/eval reference;
//! the run and its status are in [`runs`].

#[path = "eval_runs.rs"]
pub(crate) mod runs;

use std::io;
use std::path::{Component, Path, PathBuf};

use axum::Extension;
use axum::extract::{Path as RoutePath, RawQuery};
use axum::http::StatusCode;
use serde_json::{Map, Value, json};
use tokio::fs;

use crate::pipeline::guards::admin_denied;
use crate::pipeline::{Principal, Reply};

fn denied(principal: &Principal) -> Option<Reply> {
    admin_denied(principal).map(|(status, value)| Reply::status(status, value))
}

fn error(status: StatusCode, message: &str) -> Reply {
    Reply::status(status, json!({ "error": message }))
}

fn root() -> PathBuf {
    PathBuf::from("eval/results")
}

fn filename(id: &str) -> String {
    if id.as_bytes().ends_with(b".json") {
        id.to_owned()
    } else {
        format!("{id}.json")
    }
}

fn inside(root: &Path, name: &str) -> Option<PathBuf> {
    let path = Path::new(name);
    if path
        .components()
        .all(|part| matches!(part, Component::Normal(_)))
    {
        Some(root.join(path))
    } else {
        None
    }
}

struct Report {
    id: String,
    filename: String,
    timestamp: String,
    suites: Vec<Value>,
    summary: Value,
}

impl Report {
    async fn read(root: &Path, id: &str) -> Option<Self> {
        let filename = filename(id);
        let path = inside(root, &filename)?;
        let canonical = fs::canonicalize(path).await.ok()?;
        if !canonical.starts_with(root) || !fs::metadata(&canonical).await.ok()?.is_file() {
            return None;
        }
        let bytes = fs::read(canonical).await.ok()?;
        let data: Value = serde_json::from_slice(&bytes).ok()?;
        Some(Self {
            id: id.replacen(".json", "", 1),
            filename,
            timestamp: data["timestamp"].as_str().unwrap_or_default().into(),
            suites: data["suites"].as_array().cloned().unwrap_or_default(),
            summary: data.get("summary").filter(|value| !value.is_null()).cloned().unwrap_or_else(|| {
                json!({ "totalSuites": 0, "totalTests": 0, "totalPassed": 0, "totalFailed": 0, "averageScore": 0 })
            }),
        })
    }

    fn detail(&self, suites: &[Value]) -> Value {
        json!({
            "id": self.id, "filename": self.filename, "timestamp": self.timestamp,
            "suites": suites, "summary": self.summary,
        })
    }

    fn overview(&self) -> Value {
        let suites: Vec<Value> = self
            .suites
            .iter()
            .map(|suite| {
                select(
                    suite,
                    &[
                        "suite",
                        "totalTests",
                        "passed",
                        "failed",
                        "score",
                        "duration",
                        "timestamp",
                    ],
                )
            })
            .collect();
        self.detail(&suites)
    }
}

fn select(value: &Value, fields: &[&str]) -> Value {
    Value::Object(
        fields
            .iter()
            .filter_map(|&key| Some((key.into(), value.get(key)?.clone())))
            .collect(),
    )
}

async fn reports(root: &Path) -> io::Result<Vec<Report>> {
    let root = fs::canonicalize(root).await?;
    let mut files = fs::read_dir(&root).await?;
    let mut result = Vec::new();
    while let Some(file) = files.next_entry().await? {
        let name = file.file_name();
        if let Some(name) = name
            .to_str()
            .filter(|name| name.as_bytes().ends_with(b".json"))
            && let Some(report) = Report::read(&root, name).await
        {
            result.push(report);
        }
    }
    result.sort_by(|a, b| b.timestamp.cmp(&a.timestamp));
    Ok(result)
}

pub(crate) async fn results(Extension(principal): Extension<Principal>) -> Reply {
    if let Some(reply) = denied(&principal) {
        return reply;
    }
    let entries = reports(&root()).await.unwrap_or_default();
    Reply::ok(json!({ "results": entries.iter().map(Report::overview).collect::<Vec<_>>() }))
}

pub(crate) async fn result(
    Extension(principal): Extension<Principal>,
    RoutePath(id): RoutePath<String>,
) -> Reply {
    if let Some(reply) = denied(&principal) {
        return reply;
    }
    if let Ok(root) = fs::canonicalize(root()).await
        && let Some(report) = Report::read(&root, &id).await
    {
        return Reply::ok(report.detail(&report.suites));
    }
    error(StatusCode::NOT_FOUND, "Eval result not found")
}

fn comparison(reports: &[Report]) -> Value {
    let mut test_ids = Vec::new();
    let mut matrix: Map<String, Value> = Map::new();
    for report in reports {
        for suite in &report.suites {
            let Some(tests) = suite["results"].as_array() else {
                continue;
            };
            let mut in_suite = std::collections::HashSet::new();
            for test in tests {
                let Some(id) = test["testId"].as_str() else {
                    continue;
                };
                if !in_suite.insert(id) {
                    continue;
                }
                let row = matrix.entry(id.to_owned()).or_insert_with(|| {
                    test_ids.push(id);
                    json!({})
                });
                row[&report.id] = select(test, &["passed", "score", "latencyMs", "assertions"]);
            }
        }
    }
    let runs: Vec<Value> = reports.iter().map(|report| {
        json!({ "id": report.id, "timestamp": report.timestamp, "summary": report.summary })
    }).collect();
    json!({ "evalRuns": runs, "testIds": test_ids, "matrix": matrix })
}

pub(crate) async fn compare(
    Extension(principal): Extension<Principal>,
    RawQuery(query): RawQuery,
) -> Reply {
    if let Some(reply) = denied(&principal) {
        return reply;
    }
    let query = crate::routes::notifications::query_map(query.as_deref());
    let ids: Vec<_> = query
        .get("ids")
        .map_or("", String::as_str)
        .split(',')
        .filter(|id| !id.is_empty())
        .collect();
    if ids.len() < 2 {
        return error(
            StatusCode::BAD_REQUEST,
            "Provide at least 2 result IDs via ?ids=a,b",
        );
    }
    let mut reports = Vec::new();
    if let Ok(root) = fs::canonicalize(root()).await {
        for id in ids {
            if let Some(report) = Report::read(&root, id.trim()).await {
                reports.push(report);
            }
        }
    }
    if reports.len() < 2 {
        return error(
            StatusCode::NOT_FOUND,
            "Could not find enough results to compare",
        );
    }
    Reply::ok(comparison(&reports))
}

/// Mount the saved-report operations of the legacy operator evaluation API.
pub(crate) fn mount() -> Vec<(
    crate::NativeRoute,
    axum::routing::MethodRouter<std::sync::Arc<crate::AppState>>,
)> {
    use crate::NativeRoute;
    use axum::routing::{get, post};

    let route = |path| NativeRoute {
        method: "GET",
        path,
        group: Some("eval"),
    };
    vec![
        (
            NativeRoute {
                method: "POST",
                path: "/api/eval/run",
                group: Some("eval"),
            },
            post(runs::run),
        ),
        (route("/api/eval/status"), get(runs::status)),
        (route("/api/eval/results"), get(results)),
        (route("/api/eval/results/{id}"), get(result)),
        (route("/api/eval/compare"), get(compare)),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn saved_reports_enforce_admin_before_file_access()
    -> Result<(), Box<dyn std::error::Error>> {
        use axum::body::Body;
        use axum::http::Request;
        use tower::ServiceExt;

        use crate::pipeline::auth::{Credential, User};

        let upstream = "http://127.0.0.1:1".parse()?;
        let state = std::sync::Arc::new(crate::AppState::new(None, &upstream, None)?);
        for (principal, expected) in [
            (Principal::ANONYMOUS, StatusCode::UNAUTHORIZED),
            (
                Principal {
                    user: Some(User {
                        id: "reader".into(),
                        username: "reader".into(),
                        is_admin: false,
                        scopes: vec![],
                        credential: Credential::ApiToken,
                        actor_user_id: None,
                    }),
                    workspace: None,
                },
                StatusCode::FORBIDDEN,
            ),
        ] {
            let router = mount()
                .into_iter()
                .fold(axum::Router::new(), |app, (route, method)| {
                    app.route(route.path, method)
                })
                .layer(Extension(principal))
                .with_state(state.clone());
            // A non-admin's run is refused before the body, database or spawn.
            let run = Request::post("/api/eval/run").body(Body::empty())?;
            assert_eq!(router.clone().oneshot(run).await?.status(), expected);
            for path in [
                "/api/eval/status",
                "/api/eval/results",
                "/api/eval/results/unknown",
                "/api/eval/compare?ids=one,two",
            ] {
                let request = Request::builder().uri(path).body(Body::empty())?;
                assert_eq!(
                    router.clone().oneshot(request).await?.status(),
                    expected,
                    "{path}"
                );
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn report_lookup_contains_symlinks_and_skips_malformed_files()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("results");
        fs::create_dir(&root).await?;
        fs::write(
            root.join("older.json"),
            r#"{"timestamp":"2026-01-01","suites":[{"suite":"sample","results":[{}]}]}"#,
        )
        .await?;
        fs::write(root.join("newer.json"), r#"{"timestamp":"2026-02-01"}"#).await?;
        fs::write(root.join("broken.json"), "{").await?;
        #[cfg(unix)]
        {
            fs::write(temp.path().join("outside.json"), "{}").await?;
            std::os::unix::fs::symlink(temp.path().join("outside.json"), root.join("alias.json"))?;
        }
        let entries = reports(&root).await?;
        assert_eq!(
            entries
                .iter()
                .map(|report| report.id.as_str())
                .collect::<Vec<_>>(),
            ["newer", "older"]
        );
        assert_eq!(
            entries[1].overview()["suites"],
            json!([{ "suite": "sample" }])
        );
        assert_eq!(
            entries[1].detail(&entries[1].suites)["suites"][0]["results"],
            json!([{}])
        );
        Ok(())
    }

    #[test]
    fn report_paths_are_root_relative() {
        let root = Path::new("eval/results");
        assert_eq!(
            inside(root, &filename("nested/example")),
            Some(root.join("nested/example.json"))
        );
        assert!(inside(root, &filename("../results-other/example")).is_none());
        assert!(inside(root, &filename("/example")).is_none());
    }

    #[test]
    fn comparison_keeps_first_match_per_suite_and_last_matching_suite() {
        let report = Report {
            id: "run".into(),
            filename: "run.json".into(),
            timestamp: String::new(),
            suites: vec![
                json!({ "results": [
                    { "testId": "b", "passed": true },
                    { "testId": "a", "score": 1 },
                    { "testId": "a", "score": 2 },
                ] }),
                json!({ "results": [{ "testId": "b", "passed": false }] }),
            ],
            summary: json!({}),
        };
        let compared = comparison(&[report]);
        assert_eq!(compared["testIds"], json!(["b", "a"]));
        assert_eq!(
            compared["matrix"],
            json!({ "a": { "run": { "score": 1 } }, "b": { "run": { "passed": false } } })
        );
    }
}
