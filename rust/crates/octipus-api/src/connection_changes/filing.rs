//! Filing a proposed change: everything an approver has to know is collected
//! and checked here, and nothing is changed outside.

use std::sync::Arc;

use octipus_models::content::Content;
use octipus_tools::middleware::credential_refusal;
use serde_json::{Map, Value, json};

use super::{
    Asker, Call, Change, answer_hash, canonical, check_arguments, digest, locked, may_propose,
    obstacle, protection_on, role, select, settle, tell,
};
use crate::AppState;
use crate::protection_policy::level_of;
use crate::routes::spaces::{Out, display_names, refuse};
use crate::space_bridge::{self, Mode, Release, Row};
use crate::turn_tools::tool_hosts::project_connections::text_of;

const MAX_CALLS: usize = 20;
const MAX_ARGUMENT_BYTES: usize = 64 * 1024;
const MAX_REASON_CHARS: usize = 2000;
/// 2^53: from here on a number with a point or an exponent has gaps.
const EXACT: f64 = 9_007_199_254_740_992.0;
/// Of one member for one connection.
const MAX_OPEN: usize = 20;

/// One call as the agent wants it.
pub(crate) struct Wanted {
    pub(crate) tool: String,
    pub(crate) arguments: Map<String, Value>,
}

/// Whether `arguments` are what the released description of the tool asks for.
fn valid(release: &Release, arguments: &Value) -> Result<(), String> {
    let tool = &release.name;
    let definition: Value = serde_json::from_str(&release.definition).map_err(|e| e.to_string())?;
    let schema = definition.get("inputSchema").cloned().unwrap_or(json!({}));
    // References to other addresses are not followed: there is no resolver.
    let validator = jsonschema::validator_for(&schema).map_err(|_| {
        format!("The arguments of \"{tool}\" cannot be checked: its description is not valid.")
    })?;
    match validator.iter_errors(arguments).next() {
        None => Ok(()),
        Some(err) => Err(format!(
            "The arguments do not fit \"{tool}\" at \"{}\": {err}",
            err.instance_path()
        )),
    }
}

/// Whether `v` has a whole number that may not be the one that was given: one
/// that does not fit an integer was rounded when it was read.
fn rounded(v: &Value) -> bool {
    match v {
        Value::Number(n) => n.is_f64() && n.as_f64().is_none_or(|f| f.abs() >= EXACT),
        Value::Array(a) => a.iter().any(rounded),
        Value::Object(o) => o.values().any(rounded),
        _ => false,
    }
}

/// Checks the wanted calls against `releases`; what the entries are now is
/// not known yet.
fn prepared(releases: &[Release], wanted: Vec<Wanted>) -> Result<Vec<Call>, String> {
    if wanted.is_empty() || wanted.len() > MAX_CALLS {
        return Err(format!("Give 1 to {MAX_CALLS} calls."));
    }
    let find = |tool: &str, mode| releases.iter().find(|r| r.name == tool && r.is(mode));
    let mut out: Vec<Call> = Vec::new();
    for (seq, Wanted { tool, arguments }) in (1..).zip(wanted) {
        let release = find(&tool, Mode::Propose).ok_or_else(|| {
            format!("\"{tool}\" is not released for proposing changes. project_connections__list shows what is.")
        })?;
        // One template in what a server gets would be a secret nobody saw.
        if credential_refusal("mcp", &tool, &arguments).is_some() {
            return Err(format!(
                "The arguments of \"{tool}\" name a stored secret ({{{{secret:...}}}}). Stored secrets are not filled in for a connection."
            ));
        }
        let arguments = Value::Object(arguments);
        if rounded(&arguments) {
            return Err(format!(
                "The arguments of \"{tool}\" have a whole number that is too large to be kept exactly."
            ));
        }
        let text = canonical(&arguments);
        if text.len() > MAX_ARGUMENT_BYTES {
            return Err(format!("The arguments of \"{tool}\" are too long."));
        }
        // What is approved is this text; it must be what is sent.
        if text.contains("\\u0000")
            || serde_json::from_str::<Value>(&text).ok() != Some(arguments.clone())
        {
            return Err(format!(
                "The arguments of \"{tool}\" have a value that cannot be stored exactly."
            ));
        }
        valid(release, &arguments)?;
        let check = match &release.check_tool {
            None => None,
            Some(check) => Some(find(check, Mode::Read).ok_or_else(|| {
                format!("\"{tool}\" is checked with \"{check}\", which is not released for reading. An owner has to release it.")
            })?),
        };
        let check_arguments = check_arguments(release, &arguments)?;
        let entry = check_arguments.as_deref().map(meant);
        if let Some(other) = out.iter().find(|c| {
            check.is_some_and(|k| c.check_tool.as_ref() == Some(&k.name))
                && c.check_arguments.as_deref().map(meant) == entry
        }) {
            return Err(format!(
                "Calls {} and {seq} change the same entry. Put both changes into one call, or propose the second one when the first is done.",
                other.seq
            ));
        }
        out.push(Call {
            seq,
            tool,
            tool_hash: release.hash.clone(),
            arguments: text,
            check_tool: check.map(|c| c.name.clone()),
            check_hash: check.map(|c| c.hash.clone()),
            check_arguments,
            before_text: None,
            before_hash: None,
            state: "pending".into(),
            result: None,
            answer_level: None,
            started_at: None,
            finished_at: None,
        });
    }
    Ok(out)
}

/// Canonical `arguments` to compare: 1.0 is 1. What is stored and sent stays as
/// it was given.
fn meant(arguments: &str) -> Value {
    fn plain(v: &mut Value) {
        match v {
            Value::Number(n) if n.is_f64() => {
                #[allow(clippy::cast_possible_truncation)] // whole and in range
                if let Some(f) = n.as_f64()
                    && f.fract() == 0.0
                    && f.abs() < EXACT
                {
                    *v = json!(f as i64);
                }
            }
            Value::Array(a) => a.iter_mut().for_each(plain),
            Value::Object(o) => o.values_mut().for_each(plain),
            _ => {}
        }
    }
    let mut v = serde_json::from_str(arguments).unwrap_or_else(|_| json!(arguments));
    plain(&mut v);
    v
}

fn as_sent(calls: &[Call]) -> Vec<(&str, Value)> {
    calls
        .iter()
        .map(|c| (c.tool.as_str(), meant(&c.arguments)))
        .collect()
}

/// Files a change for `asker` and returns its number. `fits` is asked before
/// every question to the server and once more at the end.
pub(crate) async fn propose(
    state: &Arc<AppState>,
    asker: Asker<'_>,
    row: &Row,
    reason: &str,
    replaces: Option<i32>,
    wanted: Vec<Wanted>,
    fits: impl AsyncFn(&Row) -> Result<(), String>,
) -> Out<i32> {
    let no = |why: String| refuse("invalid_input", why);
    let db = state.db()?;
    let protection = protection_on(state).await;
    let reason = reason.trim();
    if reason.is_empty() || reason.chars().count() > MAX_REASON_CHARS || reason.contains('\0') {
        return no(format!(
            "Give a reason of at most {MAX_REASON_CHARS} characters."
        ));
    }
    let releases = space_bridge::releases(db, &row.id).await?;
    let mut calls = match prepared(&releases, wanted) {
        Ok(calls) => calls,
        Err(why) => return no(why),
    };
    if let Err(why) = read_entries(state, row, &mut calls, &fits).await {
        return no(why);
    }

    let mut tx = db.begin().await?;
    // Two at once get two numbers.
    sqlx::query("SELECT 1 FROM workspaces WHERE id = $1::uuid FOR NO KEY UPDATE")
        .bind(&row.workspace_id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("SELECT 1 FROM space_connections WHERE id = $1::uuid FOR SHARE")
        .bind(&row.id)
        .execute(&mut *tx)
        .await?;
    let Some(now) = space_bridge::row(&mut *tx, &row.id).await? else {
        return no("The connection was removed meanwhile.".to_owned());
    };
    if let Some(why) = now.unusable() {
        return no(why);
    }
    if let Err(why) = fits(&now).await {
        return no(why);
    }
    if now.endpoint_revision != row.endpoint_revision {
        return no("The connection was set up again meanwhile. Try again.".to_owned());
    }
    if !role(&mut tx, &row.workspace_id, asker.user)
        .await?
        .is_some_and(|r| may_propose(&r))
    {
        return refuse(
            "forbidden_role",
            "Your role in this space does not allow this.",
        );
    }
    let old = match replaced(&mut tx, &asker, row, replaces, &calls).await? {
        Ok(old) => old,
        Err(why) => return no(why),
    };
    // What was written in a better protected conversation stays so, also where
    // levels do not count now: the change is read again later.
    let conversation = level_of(db, &Content::of_session(asker.session)).await;
    let level = i16::try_from(conversation)
        .unwrap_or(4)
        .max(now.protection_level);
    let change = insert(&mut tx, &asker, &now, level, reason, replaces, &calls).await?;
    if let Some(old) = old {
        settle(
            &mut tx,
            &old,
            "withdrawn",
            Some(&format!("Replaced by #{}.", change.number)),
        )
        .await?;
    }
    if let Some(why) = obstacle(&mut tx, protection, &change, &calls).await? {
        return no(why);
    }
    let name = display_names(&mut tx, &[asker.user.to_owned()])
        .await?
        .pop();
    let name = name.map_or_else(|| "A member".to_owned(), |(_, name)| name);
    let title = format!("Change #{} waits for approval", change.number);
    let body = format!("{name}'s agent proposes a change in \"{}\".", now.name);
    tell(
        &mut tx,
        &change,
        "space_change_waiting",
        (&title, &body),
        |user, role| user != asker.user && super::may_decide(role),
    )
    .await?;
    tx.commit().await?;
    Ok(change.number)
}

/// Reads what the entries of `calls` are now.
async fn read_entries(
    state: &Arc<AppState>,
    row: &Row,
    calls: &mut [Call],
    fits: &impl AsyncFn(&Row) -> Result<(), String>,
) -> Result<(), String> {
    for call in calls {
        let (Some(check), Some(arguments)) = (&call.check_tool, &call.check_arguments) else {
            continue;
        };
        let arguments = serde_json::from_str(arguments).unwrap_or(Value::Null);
        let entry = match space_bridge::read(state, &row.id, check, arguments, fits).await {
            Ok(entry) if entry["isError"] == true => {
                return Err(format!(
                    "The entry for call {} could not be read: {}",
                    call.seq,
                    text_of(&entry)
                ));
            }
            Ok(entry) => entry,
            Err(trouble) => return Err(trouble.message),
        };
        call.before_text = Some(text_of(&entry).replace('\0', "\u{fffd}"));
        call.before_hash = Some(answer_hash(&entry));
    }
    Ok(())
}

/// Whether `calls` can be filed beside what is open for the connection, and
/// the waiting change that they replace.
async fn replaced(
    c: &mut sqlx::PgConnection,
    asker: &Asker<'_>,
    row: &Row,
    replaces: Option<i32>,
    calls: &[Call],
) -> Result<Result<Option<Change>, String>, sqlx::Error> {
    let open = select(
        &mut *c,
        "connection_id = $1::uuid AND (state IN ('waiting', 'approved', 'running') OR (state = 'unclear' AND resolved_at IS NULL))",
        (&row.id, ""),
    )
    .await?;
    let mut old = None;
    if let Some(number) = replaces {
        let number = number.to_string();
        let named = select(
            &mut *c,
            "workspace_id = $1::uuid AND number = $2::int",
            (&row.workspace_id, &number),
        )
        .await?;
        let own = named.into_iter().next().filter(|old| {
            old.requester_id.as_deref() == Some(asker.user) && old.connection_id == row.id
        });
        // As it is once nobody else decides about it any more.
        let now = match own {
            Some(own) => locked(&mut *c, &own.id).await?,
            None => None,
        };
        old = match now {
            Some(old) if old.state == "waiting" => Some(old),
            Some(old)
                if matches!(
                    old.state.as_str(),
                    "returned" | "rejected" | "stopped" | "expired" | "withdrawn"
                ) =>
            {
                None
            }
            _ => {
                return Ok(Err(format!(
                    "Change #{number} cannot be replaced: it is not one of yours for this connection, or it was approved."
                )));
            }
        };
    }
    let others = open
        .iter()
        .filter(|c| old.as_ref().is_none_or(|r| r.id != c.id));
    for other in others.clone() {
        let filed = super::calls(&mut *c, &other.id).await?;
        if as_sent(&filed) == as_sent(calls) {
            return Ok(Err(format!(
                "Exactly this is already proposed as change #{}, which is {}.",
                other.number,
                super::word(&other.state)
            )));
        }
    }
    let own = others
        .filter(|c| c.requester_id.as_deref() == Some(asker.user))
        .count();
    if own >= MAX_OPEN {
        return Ok(Err(format!(
            "{MAX_OPEN} changes of this member are already open for \"{}\". They have to be decided first.",
            row.name
        )));
    }
    Ok(Ok(old))
}

async fn insert(
    c: &mut sqlx::PgConnection,
    asker: &Asker<'_>,
    row: &Row,
    protection_level: i16,
    reason: &str,
    replaces: Option<i32>,
    calls: &[Call],
) -> Out<Change> {
    let number: i32 = sqlx::query_scalar(
        "SELECT coalesce(max(number), 0) + 1 FROM space_changes WHERE workspace_id = $1::uuid",
    )
    .bind(&row.workspace_id)
    .fetch_one(&mut *c)
    .await?;
    let mut change = Change {
        id: uuid::Uuid::new_v4().to_string(),
        workspace_id: row.workspace_id.clone(),
        number,
        connection_id: row.id.clone(),
        connection_name: row.name.clone(),
        endpoint_revision: row.endpoint_revision,
        protection_level,
        requester_id: Some(asker.user.to_owned()),
        session_id: asker.session.to_owned(),
        reason: reason.to_owned(),
        replaces,
        digest: String::new(),
        expires_at: String::new(),
        created_at: String::new(),
        state: "waiting".to_owned(),
        state_reason: None,
        decided_by: None,
        decided_at: None,
        comment: None,
        finished_at: None,
        resolved_by: None,
        resolved_at: None,
        happened: None,
        resolution_note: None,
        expired: false,
        late: false,
        made: 0,
        planned: i32::try_from(calls.len()).unwrap_or(i32::MAX),
    };
    change.digest = digest(&change, calls);
    sqlx::query(
        "INSERT INTO space_changes (id, workspace_id, number, connection_id, connection_name, endpoint_revision,
           protection_level, requester_id, session_id, reason, replaces, digest, expires_at)
         VALUES ($1::uuid, $2::uuid, $3, $4::uuid, $5, $6, $7, $8::uuid, $9::uuid, $10, $11, $12,
           now() + make_interval(hours => $13))",
    )
    .bind(&change.id)
    .bind(&change.workspace_id)
    .bind(change.number)
    .bind(&change.connection_id)
    .bind(&change.connection_name)
    .bind(change.endpoint_revision)
    .bind(change.protection_level)
    .bind(&change.requester_id)
    .bind(&change.session_id)
    .bind(&change.reason)
    .bind(change.replaces)
    .bind(&change.digest)
    .bind(row.change_ttl_hours)
    .execute(&mut *c)
    .await?;
    for call in calls {
        sqlx::query(
            "INSERT INTO space_change_calls (change_id, workspace_id, seq, tool, tool_hash, arguments, check_tool,
               check_hash, check_arguments, before_text, before_hash)
             VALUES ($1::uuid, $2::uuid, $3, $4, $5, $6, $7, $8, $9, $10, $11)",
        )
        .bind(&change.id)
        .bind(&change.workspace_id)
        .bind(call.seq)
        .bind(&call.tool)
        .bind(&call.tool_hash)
        .bind(&call.arguments)
        .bind(&call.check_tool)
        .bind(&call.check_hash)
        .bind(&call.check_arguments)
        .bind(&call.before_text)
        .bind(&call.before_hash)
        .execute(&mut *c)
        .await?;
    }
    Ok(change)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn release(name: &str, mode: &str, check: Option<&str>) -> Release {
        Release {
            name: name.into(),
            mode: mode.into(),
            hash: format!("hash of {name}"),
            definition: json!({"inputSchema": {"type": "object", "properties": {"id": {"type": "integer"}, "text": {}}, "required": ["id"], "additionalProperties": false}}).to_string(),
            check_tool: check.map(str::to_owned),
            check_arguments: check.map(|_| r#"{"id": "id"}"#.to_owned()),
        }
    }

    fn try_with(releases: &[Release], calls: &[(&str, Value)]) -> Result<Vec<Call>, String> {
        let wanted = calls.iter().map(|(tool, args)| Wanted {
            tool: (*tool).to_owned(),
            arguments: args.as_object().unwrap().clone(),
        });
        prepared(releases, wanted.collect())
    }

    /// The arguments as an agent's tool gets them: read by the model client.
    async fn from_model(arguments: &str) -> Value {
        use octipus_models::{ChunkStream, Request, StreamChunk, ToolCallDelta, collect};
        let call = StreamChunk {
            tool_call_delta: Some(ToolCallDelta {
                id: "c1".into(),
                name: Some("propose".into()),
                arguments: Some(arguments.into()),
            }),
            ..StreamChunk::default()
        };
        let mut stream = ChunkStream::replay("openai", vec![call]);
        let answer = collect(&mut stream, &Request::default(), |_| {}).await;
        answer.unwrap().tool_calls.remove(0).arguments
    }

    async fn from_ollama(arguments: &str) -> Value {
        use octipus_models::{Dialect, Provider, Request, collect};
        let answer = format!(
            r#"{{"message":{{"tool_calls":[{{"function":{{"name":"propose","arguments":{arguments}}}}}]}},"done":true}}"#
        );
        let app = axum::Router::new().fallback(move || async move { answer });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let provider = Provider::new("ollama", Dialect::Ollama, &url, None).unwrap();
        // Asks it for its own format.
        let mut request = Request::default();
        request.extra_body.insert("think".into(), false.into());
        let mut stream = provider.stream(&request).await.unwrap();
        let answer = collect(&mut stream, &request, |_| {}).await.unwrap();
        server.abort();
        answer.tool_calls[0].arguments.clone()
    }

    #[tokio::test]
    async fn a_number_of_the_model_is_filed_exactly_or_refused() {
        let releases = [release("add", "propose", None)];
        let exact = from_model(r#"{"id":9007199254740993}"#).await;
        let calls = try_with(&releases, &[("add", exact)]).unwrap();
        assert_eq!(calls[0].arguments, r#"{"id":9007199254740993}"#);
        // Read as a double, it is already another number.
        let rounded = from_model(r#"{"id":9007199254740993.0}"#).await;
        let err = try_with(&releases, &[("add", rounded)]).err().unwrap();
        assert!(err.contains("whole number that is too large"), "{err}");
        // Also from a provider that sends arguments as JSON, not as text.
        let rounded = from_ollama(r#"{"id":9007199254740993.0}"#).await;
        let err = try_with(&releases, &[("add", rounded)]).err().unwrap();
        assert!(err.contains("whole number that is too large"), "{err}");
    }

    #[test]
    fn only_complete_calls_of_released_tools_are_filed() {
        let releases = [
            release("get", "read", None),
            release("update", "propose", Some("get")),
            release("add", "propose", None),
        ];
        let with = |calls: &[(&str, Value)]| try_with(&releases, calls);
        let read = |text: &str| serde_json::from_str::<Value>(text).unwrap();
        let calls = with(&[
            ("update", json!({"text": "b", "id": 1})),
            ("add", json!({"id": 1})),
        ])
        .unwrap();
        assert_eq!(calls[0].arguments, r#"{"id":1,"text":"b"}"#);
        assert_eq!(calls[0].check_arguments.as_deref(), Some(r#"{"id":1}"#));
        assert_eq!(calls[0].check_hash.as_deref(), Some("hash of get"));
        assert!(calls[1].check_tool.is_none());

        for exact in ["18446744073709551615", "-9223372036854775808", "1.0", "0.1"] {
            let args = read(&format!(r#"{{"id":1,"text":{exact}}}"#));
            assert!(with(&[("add", args)]).unwrap()[0].arguments.contains(exact));
        }

        let many: Vec<_> = (0..21).map(|i| ("add", json!({"id": i}))).collect();
        for (calls, why) in [
            (vec![], "Give 1 to 20 calls"),
            (many, "Give 1 to 20 calls"),
            (
                vec![("get", json!({"id": 1}))],
                "not released for proposing",
            ),
            (
                vec![("delete", json!({"id": 1}))],
                "not released for proposing",
            ),
            (vec![("add", json!({}))], "do not fit"),
            (vec![("add", json!({"id": "1"}))], "do not fit"),
            (vec![("add", json!({"id": 1, "x": 1}))], "do not fit"),
            (
                vec![("add", json!({"id": 1, "text": "{{secret:board}}"}))],
                "stored secret",
            ),
            (
                vec![("add", json!({"id": 1, "text": "\0"}))],
                "stored exactly",
            ),
            (
                vec![("add", read(r#"{"id": 1, "text": [18446744073709551616]}"#))],
                "whole number that is too large",
            ),
            (
                vec![("add", read(r#"{"id": -9223372036854775809}"#))],
                "whole number that is too large",
            ),
            (
                vec![("add", read(r#"{"id": 9007199254740993.0}"#))],
                "whole number that is too large",
            ),
            (
                vec![("add", json!({"id": 1, "text": "x".repeat(70_000)}))],
                "too long",
            ),
            (
                vec![
                    ("update", json!({"id": 1})),
                    ("update", json!({"id": 1, "text": "x"})),
                ],
                "same entry",
            ),
            (
                vec![("update", json!({"id": 1})), ("update", json!({"id": 1.0}))],
                "same entry",
            ),
        ] {
            let err = with(&calls).err().unwrap();
            assert!(err.contains(why), "{why}: {err}");
        }
        // Its check is blocked meanwhile.
        let err = try_with(&releases[1..], &[("update", json!({"id": 1}))])
            .err()
            .unwrap();
        assert!(err.contains("not released for reading"), "{err}");
        let mut elsewhere = release("far", "propose", None);
        elsewhere.definition =
            json!({"inputSchema": {"$ref": "https://schema.example/x"}}).to_string();
        let err = try_with(&[elsewhere], &[("far", json!({}))]).err().unwrap();
        assert!(err.contains("cannot be checked"), "{err}");
    }
}
