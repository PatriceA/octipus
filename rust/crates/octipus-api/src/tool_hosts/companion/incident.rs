//! The Companion incident tools (`detect_incident`, `reopen_incident`,
//! `advance_incident`, `verify_incident`) over the state machine in
//! [`crate::companion_repo::incidents`].
//!
//! Registry seam: [`handlers`] lists the tools served, [`Companion::incident`]
//! runs one by name (`None`: not this module's). Every write goes through
//! `mutation` (the supervisor's checks, including stale authority).

use std::sync::{Arc, LazyLock};

use axum::Extension;
use axum::extract::{Path, State};
use octipus_models::js;
use octipus_tools::middleware::DispatchError;
use octipus_tools::{Handler, ToolContext, ToolError};
use serde_json::{Map, Value, json};

use super::super::route::{failed, schema, value};
use super::Companion;
use super::ops::{Authority, basis_schema, uuid_prop};
use crate::companion_repo::incidents::{self, Error, Step};
use crate::companion_supervisor::Scope;
use crate::pipeline::Principal;
use crate::routes::companion as routes;
use crate::turn_tools::{AgentRef, Turn, run_shell_checked};

/// The tools this module serves.
pub(super) fn handlers() -> Vec<Handler> {
    static HANDLERS: LazyLock<Vec<Handler>> = LazyLock::new(build);
    HANDLERS.clone()
}

fn build() -> Vec<Handler> {
    let h = |name, description: &'static str, props: Value, required: &[&str], action| Handler {
        name,
        description,
        parameters: schema(&props, required),
        permission_action: action,
    };
    let id = || uuid_prop("Goal ID");
    let incident = || uuid_prop("Incident ID");
    let revision = || json!({ "type": "integer", "minimum": 0 });
    let mut basis = basis_schema();
    basis["description"] = json!("Quote the owner's current message asking to retry.");
    vec![
        h(
            "verify_incident",
            "Run a fresh incident check in this affected project session using its registered shell runtime and current shell policy. Persist passing or failing evidence; only exit 0 without interruption passes. For uncertain actions inspect effects, supply actionId and actionOutcome. This never replays the uncertain action.",
            json!({
                "id": id(), "incidentId": incident(),
                "command": { "type": "string", "minLength": 1, "maxLength": 20000 },
                "cwd": { "type": "string", "minLength": 1 },
                "timeout": { "type": "integer", "minimum": 1, "maximum": 1_800_000 },
                "network": { "type": "boolean" }, "useShell": { "type": "boolean" },
                "actionId": uuid_prop("The uncertain action this check inspects"),
                "actionOutcome": { "type": "string", "enum": ["verified_present", "verified_absent"] },
            }),
            &["id", "incidentId", "command"],
            "execute",
        ),
        h(
            "detect_incident",
            "Inspect a current supervised failure and persist one incident. Returns null when no persisted blocker exists. Classification is an investigation hint. Never retry an unknown effect.",
            json!({ "id": id(), "sessionId": uuid_prop("A session linked to the goal") }),
            &["id", "sessionId"],
            "write",
        ),
        h(
            "reopen_incident",
            "Apply the owner’s explicit request to retry an escalated incident. Available only during an owner-requested turn, never a background wake. Reopens exactly one strategy; does not dispatch, grant shell access, replay unknown effects or mark recovery verified. Read current incident revision first. Do not use for a status question or without the owner asking to retry.",
            json!({ "id": id(), "incidentId": incident(), "expectedRevision": revision(), "basis": basis }),
            &["id", "incidentId", "expectedRevision", "basis"],
            "execute",
        ),
        h(
            "advance_incident",
            "Record a distinct repair strategy before dispatch. A repeated or exhausted strategy escalates once. Resolve only with fresh passing verification in the affected session with detail.checkScope=incident:<incidentId>. A repair does not complete the goal.",
            json!({
                "id": id(), "incidentId": incident(), "expectedRevision": revision(),
                "strategy": { "type": "string", "minLength": 1, "maxLength": 2000 },
                "evidenceId": uuid_prop("A fresh passing verification of this incident"),
            }),
            &["id", "incidentId", "expectedRevision"],
            "write",
        ),
    ]
}

/// A refusal is the tool's `{ error, code }` result (as the route's reply);
/// only a database failure is an error.
fn out(r: Result<Value, Error>) -> Result<Value, ToolError> {
    match r {
        Ok(v) => Ok(v),
        Err(Error::Refused(code, message)) => Ok(json!({ "error": message, "code": code })),
        Err(Error::Db(e)) => Err(failed(e.to_string())),
    }
}

fn revision(args: &Map<String, Value>) -> Result<i64, ToolError> {
    args.get("expectedRevision")
        .and_then(Value::as_i64)
        .filter(|n| *n >= 0)
        .ok_or_else(|| failed("expectedRevision: Too small or not an integer"))
}

fn authority(a: Option<&Authority>) -> Option<(&str, i64)> {
    a.map(|a| (a.settings_id.as_str(), a.revision))
}

/// The optional string argument `key`, within `1..=max` UTF-16 units.
fn bounded(args: &Map<String, Value>, key: &str, max: usize) -> Result<Option<String>, ToolError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if (1..=max).contains(&js::utf16_len(s)) => Ok(Some(s.clone())),
        Some(_) => Err(failed(format!("{key}: Invalid string length"))),
    }
}

impl Companion {
    /// `Some(result)` when `name` is one of [`handlers`].
    pub(super) async fn incident(
        &self,
        name: &str,
        args: &Map<String, Value>,
        ctx: &ToolContext,
        p: &Principal,
    ) -> Option<Result<Value, ToolError>> {
        Some(match name {
            "detect_incident" => self.detect_incident(args, ctx, p).await,
            "reopen_incident" => self.reopen_incident(args, ctx, p).await,
            "advance_incident" => self.advance_incident(args, ctx, p).await,
            "verify_incident" => Box::pin(self.verify_incident(args, ctx, p)).await,
            _ => return None,
        })
    }

    fn scope(ctx: &ToolContext) -> Result<Scope, ToolError> {
        Ok(Scope {
            user_id: ctx.user_id.clone(),
            workspace_id: ctx
                .workspace_id
                .clone()
                .ok_or_else(|| failed("Companion supervision requires your personal workspace"))?,
        })
    }

    async fn detect_incident(
        &self,
        args: &Map<String, Value>,
        ctx: &ToolContext,
        p: &Principal,
    ) -> Result<Value, ToolError> {
        let (id, session) = (Self::uuid(args, "id")?, Self::uuid(args, "sessionId")?);
        self.prepare(ctx).await?;
        let auth = self.mutation(ctx, p, Some(&id), false).await?;
        if let Err(e) = self.read_goal(&id, ctx).await? {
            return Ok(e);
        }
        // `detectIncident` inspects the session first: its link check and the
        // goal's protection raise to the session's.
        let seen = value(
            routes::inspect_session(
                State(Arc::clone(&self.front.state)),
                Extension(p.clone()),
                Path((id.clone(), session.clone())),
            )
            .await,
        )?;
        if seen.get("error").is_some() {
            return Ok(seen);
        }
        out(incidents::detect(
            self.pool()?,
            &Self::scope(ctx)?,
            &id,
            &session,
            authority(auth.as_ref()),
        )
        .await
        .map(|i| i.unwrap_or(Value::Null)))
    }

    async fn reopen_incident(
        &self,
        args: &Map<String, Value>,
        ctx: &ToolContext,
        p: &Principal,
    ) -> Result<Value, ToolError> {
        if ctx.trigger != "user" {
            return Err(failed(
                "Reopening an escalated incident requires an explicit owner retry request",
            ));
        }
        let (id, incident) = (Self::uuid(args, "id")?, Self::uuid(args, "incidentId")?);
        let expected = revision(args)?;
        self.prepare(ctx).await?;
        // The checks only: the reopen itself is the owner's, bound to no authority.
        self.mutation(ctx, p, Some(&id), false).await?;
        let detail = match self.read_goal(&id, ctx).await? {
            Ok(d) => d,
            Err(e) => return Ok(e),
        };
        self.basis(ctx, args.get("basis"), Some(&detail["goal"]), true)
            .await?;
        let turn = Some(ctx.agent_id.as_str()).filter(|t| !t.is_empty());
        out(incidents::reopen(
            self.pool()?,
            &Self::scope(ctx)?,
            &id,
            &incident,
            expected,
            turn,
            None,
        )
        .await)
    }

    async fn advance_incident(
        &self,
        args: &Map<String, Value>,
        ctx: &ToolContext,
        p: &Principal,
    ) -> Result<Value, ToolError> {
        let (id, incident) = (Self::uuid(args, "id")?, Self::uuid(args, "incidentId")?);
        let expected = revision(args)?;
        let strategy = bounded(args, "strategy", 2000)?;
        let evidence = match args.get("evidenceId") {
            None | Some(Value::Null) => None,
            Some(_) => Some(Self::uuid(args, "evidenceId")?),
        };
        let step = match (&strategy, &evidence) {
            (Some(s), None) => Step::Strategy(s),
            (None, Some(e)) => Step::Evidence(e),
            _ => return Err(failed("Provide either strategy or evidenceId, not both")),
        };
        self.prepare(ctx).await?;
        let auth = self.mutation(ctx, p, Some(&id), false).await?;
        if let Err(e) = self.read_goal(&id, ctx).await? {
            return Ok(e);
        }
        out(incidents::advance(
            self.pool()?,
            &Self::scope(ctx)?,
            &id,
            &incident,
            expected,
            step,
            authority(auth.as_ref()),
        )
        .await)
    }

    #[allow(clippy::too_many_lines)] // Node's checks, in Node's order, then the run
    async fn verify_incident(
        &self,
        args: &Map<String, Value>,
        ctx: &ToolContext,
        p: &Principal,
    ) -> Result<Value, ToolError> {
        let (id, incident_id) = (Self::uuid(args, "id")?, Self::uuid(args, "incidentId")?);
        let command = match args.get("command") {
            Some(Value::String(c)) if (1..=20_000).contains(&js::utf16_len(c)) => c.clone(),
            _ => return Err(failed("command: Invalid string length")),
        };
        let outcome = match args.get("actionOutcome") {
            None | Some(Value::Null) => None,
            Some(Value::String(o))
                if matches!(o.as_str(), "verified_present" | "verified_absent") =>
            {
                Some(o.clone())
            }
            Some(_) => return Err(failed("actionOutcome: Invalid option")),
        };
        let action = match args.get("actionId") {
            None | Some(Value::Null) => None,
            Some(_) => Some(Self::uuid(args, "actionId")?),
        };
        // `shellArgs`: what the shell run is given and judged as.
        let mut shell = Map::new();
        shell.insert("command".into(), json!(command));
        for key in ["cwd", "network", "useShell"] {
            match (key, args.get(key)) {
                (_, None | Some(Value::Null)) => {}
                ("cwd", Some(v @ Value::String(c))) if !c.is_empty() => {
                    shell.insert(key.into(), v.clone());
                }
                ("network" | "useShell", Some(v @ Value::Bool(_))) => {
                    shell.insert(key.into(), v.clone());
                }
                _ => return Err(failed(format!("{key}: Invalid type"))),
            }
        }
        match args.get("timeout") {
            None | Some(Value::Null) => {}
            Some(t) => {
                let ms = t
                    .as_i64()
                    .filter(|n| (1..=1_800_000).contains(n))
                    .ok_or_else(|| failed("timeout: Too small, too big or not an integer"))?;
                shell.insert("timeout".into(), json!(ms));
            }
        }
        self.prepare(ctx).await?;
        let auth = self.mutation(ctx, p, Some(&id), false).await?;
        let detail = match self.read_goal(&id, ctx).await? {
            Ok(d) => d,
            Err(e) => return Ok(e),
        };
        let scope = Self::scope(ctx)?;
        let db = self.pool()?;
        let found = match incidents::list(db, &scope, &id).await {
            Ok(rows) => rows.into_iter().find(|r| r["id"] == incident_id),
            Err(e) => return out(Err(e)),
        };
        let owned = |i: &Value| {
            detail["links"].as_array().is_some_and(|l| {
                l.iter().any(|k| {
                    k["active"] == true
                        && k["ownership"] == "owner"
                        && k["sessionId"] == i["sessionId"]
                })
            })
        };
        let Some(incident) = found.filter(owned) else {
            return Err(failed("An affected owned session is required"));
        };
        let target = incident["sessionId"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let row: Option<(String, Option<String>)> = sqlx::query_as(
            "SELECT status::text, context->>'projectPath' FROM sessions
             WHERE id = $1::uuid AND user_id = $2::uuid AND workspace_id = $3::uuid",
        )
        .bind(&target)
        .bind(&ctx.user_id)
        .bind(&scope.workspace_id)
        .fetch_optional(db)
        .await
        .map_err(|e| failed(e.to_string()))?;
        let Some((_, project_path)) = row.filter(|r| r.0 == "active") else {
            return Err(failed("Affected runtime is paused or unavailable"));
        };
        // The caller is a supervisor exactly when `mutation` bound an authority.
        if ctx.session_id != target && auth.is_none() {
            return Err(failed("Only the supervisor can verify another session"));
        }
        if auth.is_some() {
            let st = value(
                routes::get_settings(State(Arc::clone(&self.front.state)), Extension(p.clone()))
                    .await,
            )?;
            if st["enabled"] != json!(true) || st["autonomy"] != json!("repair") {
                return Err(failed("Incident verification requires repair autonomy"));
            }
        }
        let turn = Turn {
            agent: AgentRef::Fixed(ctx.agent_id.clone()),
            user_id: ctx.user_id.clone(),
            session_id: target.clone(),
            workspace_id: ctx.workspace_id.clone(),
            role: ctx.role.clone(),
            root: ctx.root,
            topic: ctx.topic.clone(),
            model_name: ctx.model_name.clone(),
            funding: ctx.funding.clone(),
            trigger: ctx.trigger.clone(),
            companion_revision: ctx.companion_authority_revision,
        };
        // The route allows the call before the incident moves to `verifying`.
        let begin = {
            let (scope, id, incident_id) = (scope.clone(), id.clone(), incident_id.clone());
            let auth = auth.as_ref().map(|a| (a.settings_id.clone(), a.revision));
            let db = db.clone();
            async move {
                let a = auth.as_ref().map(|(s, r)| (s.as_str(), *r));
                match incidents::begin_verification(&db, &scope, &id, &incident_id, a).await {
                    Ok(_) => Ok(()),
                    Err(Error::Refused(_, m)) => Err(m),
                    Err(Error::Db(e)) => Err(e.to_string()),
                }
            }
        };
        let run = Box::pin(run_shell_checked(
            &self.front.state,
            turn,
            project_path,
            shell,
            begin,
        ))
        .await;
        // `persistCompanionSource` + `carry`: the run may have changed the goal's sources.
        let carried = self.read_goal(&id, ctx).await;
        let result = run.map_err(|e| match e {
            DispatchError::NotExecuted(m) => ToolError::NotExecuted(m),
            other => failed(other.message()),
        })?;
        let _ = carried?;
        let passed = result["exitCode"] == json!(0)
            && ["killed", "timedOut", "aborted"]
                .iter()
                .all(|k| !js::truthy(&result[*k]));
        let mut detail = json!({
            "checkScope": format!("incident:{incident_id}"), "command": command, "exitCode": result["exitCode"],
        });
        if let Some(a) = &action {
            detail["actionId"] = json!(a);
        }
        if let Some(o) = &outcome {
            detail["actionOutcome"] = json!(o);
        }
        let evidence: String = sqlx::query_scalar(
            "INSERT INTO verification_evidence (session_id, kind, passed, detail)
             VALUES ($1::uuid, 'adhoc', $2, $3::jsonb) RETURNING id::text",
        )
        .bind(&target)
        .bind(passed)
        .bind(detail.to_string())
        .fetch_one(db)
        .await
        .map_err(|e| failed(e.to_string()))?;
        Ok(json!({ "evidenceId": evidence, "passed": passed, "result": result }))
    }
}
