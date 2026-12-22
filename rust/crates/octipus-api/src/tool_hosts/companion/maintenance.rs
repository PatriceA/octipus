//! The Companion maintenance and activation tools (`start_maintenance`,
//! `maintenance_run`, `maintenance_inspect`, `maintenance_check`,
//! `maintenance_review`, `activate`, `reconcile_activation`).
//!
//! Registry seam: [`handlers`] lists the tools served, [`Companion::maintenance`]
//! runs one by name (`None`: not this module's). Only `start_maintenance`
//! writes through the supervisor's `mutationService` checks; the rest act as
//! the maintenance session itself and need its delegated profile to hold
//! at the call ([`octipus_tools::companion::maintenance_profile`]).

use std::sync::{Arc, LazyLock};

use axum::Extension;
use axum::extract::{Path, State};
use octipus_models::js;
use octipus_tools::{Handler, ToolContext, ToolError};
use serde_json::{Map, Value, json};

use super::super::route::{failed, json_body, schema, value};
use super::Companion;
use crate::companion_supervisor::maintenance::{self as runtime, Host, Run};
use crate::companion_supervisor::{activation, maintenance_evidence as evidence};
use crate::pipeline::Principal;
use crate::pipeline::workspace::is_uuid;
use crate::routes::companion::{self as routes, Maintenance};

const MAX_OFFSET: u64 = 2_097_152;

/// The tools this module serves, built once (their texts are leaked once).
pub(super) fn handlers() -> Vec<Handler> {
    static HANDLERS: LazyLock<Vec<Handler>> = LazyLock::new(build);
    HANDLERS.clone()
}

fn uuid_prop(description: &str) -> Value {
    json!({ "type": "string", "format": "uuid", "description": description })
}

#[allow(clippy::too_many_lines)] // one entry per tool
fn build() -> Vec<Handler> {
    let h = |name, description: &'static str, props: Value, required: &[&str], action| Handler {
        name,
        description,
        parameters: schema(&props, required),
        permission_action: action,
    };
    vec![
        h(
            "start_maintenance",
            "Start one linked maintenance session using the owner-configured maintenance runtime. Reuse existing maintenance work. It runs on the Companion model (an API or local model), because native CLI sessions cannot enforce this restricted toolbox. basis: the owner's exact words asking for this ({source:\"owner_message\"} in an owner turn, or {source:\"goal\"} quoting the goal's ownerWords). The server checks the quote; it records why you acted and never widens permissions.",
            json!({
                "id": uuid_prop("Goal ID"),
                "input": { "type": "object", "properties": {
                    "requestKey": uuid_prop("Stable request key; reuse it after a lost response"),
                    "expectedRevision": { "type": "integer", "minimum": 0 },
                }, "required": ["requestKey", "expectedRevision"] },
                "basis": {
                    "type": "object",
                    "properties": {
                        "source": { "type": "string", "enum": ["owner_message", "goal"] },
                        "quote": { "type": "string", "minLength": 4, "maxLength": 400, "description": "The owner's exact words asking for this." },
                    },
                    "required": ["source", "quote"], "additionalProperties": false,
                },
            }),
            &["id", "input", "basis"],
            "execute",
        ),
        h(
            "maintenance_run",
            "Run work in this session\u{2019}s operator-configured maintenance runtime, with approved writable directories and optional host services/SSH-agent. Policy DENY remains effective. Preserve unrelated edits, test and review source changes, and verify the affected project runtime. Never copy private keys.",
            json!({
                "command": { "type": "string", "minLength": 1, "maxLength": 20000 },
                "cwd": { "type": "string", "minLength": 1 },
                "timeout": { "type": "integer", "minimum": 1, "maximum": 1_800_000 },
                "network": { "type": "boolean" },
                "useShell": { "type": "boolean" },
            }),
            &["command", "cwd"],
            "execute",
        ),
        h(
            "maintenance_inspect",
            "Read a bounded file chunk or directory listing from approved maintenance roots. This is the independent maintenance reviewer\u{2019}s read-only source access.",
            json!({
                "path": { "type": "string", "minLength": 1 },
                "offset": { "type": "integer", "minimum": 0, "maximum": MAX_OFFSET },
            }),
            &["path"],
            "read",
        ),
        h(
            "maintenance_check",
            "Run tests/build in the registered maintenance runtime and persist evidence bound to current source. activation checks inspect service state after an unknown launcher outcome; never replay the restart.",
            json!({
                "root": { "type": "string", "minLength": 1 },
                "kind": { "type": "string", "enum": ["tests", "build", "activation"] },
                "command": { "type": "string", "minLength": 1, "maxLength": 20000 },
                "activationId": uuid_prop("The unknown activation receipt an activation check inspects"),
            }),
            &["root", "kind", "command"],
            "execute",
        ),
        h(
            "maintenance_review",
            "Record an independent child reviewer verdict for current maintenance source. Root implementers cannot self-approve. Review actual changes and validation before recording the verdict.",
            json!({
                "root": { "type": "string", "minLength": 1 },
                "passed": { "type": "boolean" },
                "summary": { "type": "string", "minLength": 1, "maxLength": 4000 },
            }),
            &["root", "passed", "summary"],
            "execute",
        ),
        h(
            "reconcile_activation",
            "Reconcile an unknown activation receipt using a fresh passing service-state check. Frees the receipt without repeating activation.",
            json!({ "activationId": uuid_prop("Activation receipt"), "evidenceId": uuid_prop("A fresh passing activation check") }),
            &["activationId", "evidenceId"],
            "execute",
        ),
        h(
            "activate",
            "Queue activation from a maintenance session using a fixed detached Octipus launcher. Requires the operator activation capability. Default policy waits for active work; the receipt survives restart. Restart completion still needs version and affected-runtime verification.",
            json!({ "requestKey": uuid_prop("Stable request key"), "root": { "type": "string", "minLength": 1 } }),
            &["requestKey", "root"],
            "execute",
        ),
    ]
}

/// A string argument of `min..=max` UTF-16 units.
fn text(args: &Map<String, Value>, key: &str, min: usize, max: usize) -> Result<String, ToolError> {
    match args.get(key) {
        Some(Value::String(s)) if (min..=max).contains(&js::utf16_len(s)) => Ok(s.clone()),
        _ => Err(ToolError::NotExecuted(format!("{key}: Invalid input"))),
    }
}

fn flag(args: &Map<String, Value>, key: &str) -> Result<Option<bool>, ToolError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        _ => Err(ToolError::NotExecuted(format!(
            "{key}: Invalid input: expected boolean"
        ))),
    }
}

/// An integer argument in `min..=max`.
fn int(args: &Map<String, Value>, key: &str, min: u64, max: u64) -> Result<Option<u64>, ToolError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_u64()
            .filter(|n| (min..=max).contains(n))
            .map(Some)
            .ok_or_else(|| {
                ToolError::NotExecuted(format!("{key}: Too big, too small or not an integer"))
            }),
    }
}

impl Companion {
    /// `Some(result)` when `name` is one of [`handlers`].
    pub(super) async fn maintenance(
        &self,
        name: &str,
        args: &Map<String, Value>,
        ctx: &ToolContext,
        p: &Principal,
    ) -> Option<Result<Value, ToolError>> {
        Some(match name {
            "start_maintenance" => self.start_maintenance(args, ctx, p).await,
            "maintenance_run" => self.maintenance_run(args, ctx).await,
            "maintenance_inspect" => self.maintenance_inspect(args, ctx).await,
            "maintenance_check" => self.maintenance_check(args, ctx).await,
            "maintenance_review" => self.maintenance_review(args, ctx).await,
            "reconcile_activation" => self.reconcile_activation(args, ctx).await,
            "activate" => self.activate(args, ctx).await,
            _ => return None,
        })
    }

    fn app(&self) -> &crate::AppState {
        &self.front.state
    }

    /// `startMaintenance` behind `mutationService`: one maintenance session
    /// linked to the goal, on the owner's Companion model.
    #[allow(clippy::too_many_lines)] // `startMaintenance`'s checks, in Node's order
    async fn start_maintenance(
        &self,
        args: &Map<String, Value>,
        ctx: &ToolContext,
        p: &Principal,
    ) -> Result<Value, ToolError> {
        let id = Self::uuid(args, "id")?;
        self.prepare(ctx).await?;
        let auth = self.mutation(ctx, p, Some(&id), false).await?;
        let detail = match self.read_goal(&id, ctx).await? {
            Ok(d) => d,
            Err(e) => return Ok(e),
        };
        let basis = self
            .basis(ctx, args.get("basis"), Some(&detail["goal"]), false)
            .await?;
        let mut input = args
            .get("input")
            .and_then(Value::as_object)
            .cloned()
            .ok_or_else(|| failed("input: Invalid input: expected object"))?;
        input.remove("projectPath");
        input.remove("sourceSessionId");
        if is_uuid(&ctx.session_id) {
            input.insert("sourceSessionId".into(), json!(ctx.session_id));
        }
        let conflict = |m: &str| Ok(json!({ "error": m }));
        let host = Host::read(self.app())
            .await
            .ok_or_else(|| failed("Maintenance authority is unavailable"))?;
        let rt = host.runtime(&ctx.user_id).map_err(failed)?;
        let state = || State(Arc::clone(&self.front.state));
        let settings = value(routes::get_settings(state(), Extension(p.clone())).await)?;
        if settings.get("error").is_some() {
            return Ok(settings);
        }
        if settings["enabled"] != json!(true) || settings["autonomy"] != json!("repair") {
            return conflict("Enable repair autonomy before starting maintenance");
        }
        // The restricted toolbox holds only on API/local models: the Companion model, never a topic lane.
        let named = settings["modelName"].as_str().map_or("", js::trim);
        let model = if named.is_empty() {
            None
        } else {
            routes::companion_model(self.pool()?, &ctx.user_id, named)
                .await
                .ok()
        };
        let Some(model) = model else {
            return conflict(
                "Maintenance runs on the Companion model; set an API or local tool-capable Companion model under Models",
            );
        };
        let key = input
            .get("requestKey")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        // A retry after a lost response gets its own receipt back from the
        // route (its request-key check), not the reuse refusal.
        let retried: bool = is_uuid(&key)
            && sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM companion_actions WHERE goal_id = $1::uuid AND request_key = $2::uuid)",
            )
            .bind(&id)
            .bind(&key)
            .fetch_one(self.pool()?)
            .await
            .map_err(|e| failed(e.to_string()))?;
        if !retried {
            let reuse: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM companion_session_links l JOIN sessions s ON s.id = l.session_id
                  WHERE l.goal_id = $1::uuid AND l.active
                    AND s.context->'companionMaintenance'->>'binding' = $2
                    AND s.context->'companionMaintenance'->>'authorityRevision' = $3)",
            )
            .bind(&id)
            .bind(&rt.binding)
            .bind(settings["revision"].as_i64().unwrap_or_default().to_string())
            .fetch_one(self.pool()?)
            .await
            .map_err(|e| failed(e.to_string()))?;
            if reuse {
                return conflict("Reuse the existing maintenance session");
            }
        }
        let (h, b) = json_body(input);
        let maintenance = Maintenance {
            binding: rt.binding,
            model,
        };
        let stamp = Self::stamp(Some(&basis), auth.as_ref());
        let reply = routes::start_session_with(
            state(),
            Extension(p.clone()),
            Path(id.clone()),
            h,
            b,
            &stamp,
            Some(&maintenance),
        )
        .await;
        let out = value(reply)?;
        if out.get("error").is_some() {
            return Ok(out);
        }
        if let Err(e) = self.read_goal(&id, ctx).await? {
            return Ok(e);
        }
        Ok(out)
    }

    async fn maintenance_run(
        &self,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        let input = Run {
            command: text(args, "command", 1, 20_000)?,
            cwd: text(args, "cwd", 1, usize::MAX)?,
            timeout_ms: int(args, "timeout", 1, 1_800_000)?,
            network: flag(args, "network")? == Some(true),
            use_shell: flag(args, "useShell")? == Some(true),
        };
        let result = runtime::run(self.app(), ctx, input).await?;
        Ok(runtime::result_json(&result))
    }

    async fn maintenance_inspect(
        &self,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        let path = text(args, "path", 1, usize::MAX)?;
        let offset = int(args, "offset", 0, MAX_OFFSET)?.unwrap_or_default();
        let (out, secret) = runtime::inspect(
            self.app(),
            ctx,
            &path,
            usize::try_from(offset).unwrap_or_default(),
        )
        .await?;
        if out.get("content").is_some() {
            let extra: &[&'static str] = if secret {
                &["private", "suspicious", "secret"]
            } else {
                &["private", "suspicious"]
            };
            self.carry(ctx, None, &Value::Null, extra).await?;
        }
        Ok(out)
    }

    async fn maintenance_check(
        &self,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        let kind = text(args, "kind", 1, 20)?;
        if !["tests", "build", "activation"].contains(&kind.as_str()) {
            return Err(failed(
                "kind: Invalid option: expected one of \"tests\"|\"build\"|\"activation\"",
            ));
        }
        let activation = match args.get("activationId") {
            None | Some(Value::Null) => None,
            Some(_) => Some(Self::uuid(args, "activationId")?),
        };
        evidence::record_check(
            self.app(),
            ctx,
            &text(args, "root", 1, usize::MAX)?,
            &kind,
            &text(args, "command", 1, 20_000)?,
            activation.as_deref(),
        )
        .await
    }

    async fn maintenance_review(
        &self,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        let passed = flag(args, "passed")?
            .ok_or_else(|| failed("passed: Invalid input: expected boolean"))?;
        evidence::record_review(
            self.app(),
            ctx,
            &text(args, "root", 1, usize::MAX)?,
            passed,
            &text(args, "summary", 1, 4000)?,
        )
        .await
    }

    async fn reconcile_activation(
        &self,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        activation::reconcile(
            self.app(),
            ctx,
            &Self::uuid(args, "activationId")?,
            &Self::uuid(args, "evidenceId")?,
        )
        .await
    }

    async fn activate(
        &self,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        activation::queue(
            self.app(),
            ctx,
            &Self::uuid(args, "requestKey")?,
            &text(args, "root", 1, usize::MAX)?,
        )
        .await
    }
}
