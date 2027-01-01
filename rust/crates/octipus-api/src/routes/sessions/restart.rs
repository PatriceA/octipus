//! A clean conversation needs a different identity. A message edit or a clear
//! cannot revoke a CLI resume handle or untaint a session's other records.
use super::{
    AppState, Arc, AssertSqlSafe, Bytes, Extension, Failure, Path, Principal, Refusal, Reply,
    State, StatusCode, Value, Workspace, body_object, delete_in, done, find_scoped, has_chat_scope,
    json, may_act, not_found, parse_row, reply, repos_can, session_json, sessions_removed, user_of,
    uuid_param,
};

fn conflict(why: &str) -> Refusal {
    reply(StatusCode::CONFLICT, json!({"error":why}))
}

/// POST /api/sessions/{id}/restart. The caller must say which role they
/// expect, so a stale Companion tab can never start a general chat.
pub(crate) async fn restart(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    uuid_param(&id)?;
    let b = body_object(&bytes)?;
    let flag = |name: &str| {
        b.get(name)
            .and_then(Value::as_bool)
            .ok_or_else(|| Failure::Validation("body".into()))
    };
    let companion = flag("companion")?;
    let delete = flag("deletePrevious")?;
    done(restart_owned(&state, &p, &id, companion, delete).await)
}

async fn restart_owned(
    state: &AppState,
    p: &Principal,
    id: &str,
    companion: bool,
    delete: bool,
) -> super::Out<Reply> {
    let user = &user_of(p)?.id;
    if !has_chat_scope(p) {
        return Err(reply(
            StatusCode::FORBIDDEN,
            json!({"error":"Chat scope required"}),
        ));
    }
    let db = state.db()?;
    let source = find_scoped(db, p, id).await?.ok_or_else(not_found)?;
    if !may_act(Some(&source), user) {
        return Err(not_found());
    }
    repos_can(p, "run_agent")?;
    let ws = source.workspace_id();
    let _idle = state
        .agents
        .get()
        .map(|host| {
            host.service
                .turns
                .reserve_idle(
                    id,
                    octipus_agent::service::TurnOptions {
                        private: true,
                        ..octipus_agent::service::TurnOptions::default()
                    },
                )
                .ok_or_else(|| {
                    conflict("Wait for the current reply or stop it before starting fresh.")
                })
        })
        .transpose()?;
    let mut tx = db.begin().await?;
    if companion {
        let Some(Workspace::Personal { id: workspace }) = &p.workspace else {
            return Err(not_found());
        };
        if Some(workspace.as_str()) != ws
            || !super::super::companion::active_scope(&mut tx, workspace, user).await?
        {
            return Err(not_found());
        }
    }
    // Same lock order as saving Companion settings. Use only its saved
    // model, never a model or context supplied by the browser.
    let model: Option<String> = sqlx::query_scalar(
        "SELECT model_name FROM companion_settings WHERE user_id=$1::uuid
             AND workspace_id=$2::uuid AND supervisor_session_id=$3::uuid FOR UPDATE",
    )
    .bind(user)
    .bind(ws)
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    let eligible: Option<bool> = sqlx::query_scalar(
            "SELECT coalesce((context->'companionSupervisor') NOT IN ('false'::jsonb,'null'::jsonb),false)
             FROM sessions WHERE id=$1::uuid AND user_id=$2::uuid AND workspace_id IS NOT DISTINCT FROM $3::uuid
               AND kind='chat' AND channel_type='webchat' AND group_channel_id IS NULL
               AND NOT (coalesce(context,'{}'::jsonb) ?| ARRAY['remoteRoom','linkedRoomId','companionMaintenance'])
             FOR UPDATE"
        ).bind(id).bind(user).bind(ws).fetch_optional(&mut *tx).await?;
    if eligible != Some(companion) || companion != model.is_some() {
        return Err(conflict(
            "This conversation changed. Reopen the current chat and try again.",
        ));
    }
    if companion {
        if model.as_deref().is_none_or(|m| m.trim().is_empty()) {
            return Err(conflict(
                "Choose a Companion model in this personal workspace first.",
            ));
        }
        let busy:bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM companion_wakes w
                JOIN companion_settings c ON c.id=w.settings_id WHERE c.supervisor_session_id=$1::uuid
                AND w.status IN ('running','unknown'))").bind(id).fetch_one(&mut *tx).await?;
        if busy {
            return Err(conflict(
                "Companion is finishing a background check. Try again when it finishes.",
            ));
        }
    }
    let (prefix, title, context) = match model {
        Some(m) => (
            "companion-controller:",
            "Companion project coordination",
            json!({"companionSupervisor":{"modelName":m}}),
        ),
        None => ("chat-", "New Chat", json!({})),
    };
    let row: String = sqlx::query_scalar(AssertSqlSafe(format!(
            "INSERT INTO sessions (user_id,workspace_id,channel_type,channel_id,title,context,pinned)
             VALUES ($1::uuid,$2::uuid,'webchat',$3::text || gen_random_uuid()::text,$4,$5::jsonb,$6)
             RETURNING {}",session_json("sessions")
        ))).bind(user).bind(ws).bind(prefix).bind(title).bind(context.to_string()).bind(companion)
        .fetch_one(&mut *tx).await?;
    let created = parse_row(&row)?;
    if companion {
        sqlx::query("UPDATE companion_settings SET supervisor_session_id=$1::uuid, updated_at=now()
                WHERE user_id=$2::uuid AND workspace_id=$3::uuid AND supervisor_session_id=$4::uuid")
                .bind(created["id"].as_str()).bind(user).bind(ws).bind(id).execute(&mut *tx).await?;
        if !delete {
            sqlx::query("UPDATE sessions SET settled_at=now(), context=jsonb_set(context,'{previousCompanion}','true') WHERE id=$1::uuid")
                    .bind(id).execute(&mut *tx).await?;
        }
    }
    // Preserve the highest observed level for the deletion tombstone.
    if let Some(level) = octipus_tools::session_level::raised_level(id) {
        sqlx::query("UPDATE sessions SET protection_level=greatest(protection_level,$2::bigint)::smallint WHERE id=$1::uuid")
                .bind(id).bind(level).execute(&mut *tx).await?;
    }
    if delete && !delete_in(&mut tx, id).await? {
        return Err(not_found());
    }
    tx.commit().await?;
    if delete {
        sessions_removed(state, &[id.to_owned()]);
        crate::trace_store::session_deleted(state, id).await;
    }
    Ok(Reply::ok(created))
}
