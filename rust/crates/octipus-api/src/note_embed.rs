//! The embedding side of the note service over the install's embedding
//! client ([`InstallHost`]): `NoteService.indexChunks` (index on write),
//! `SuggestionService.suggestForNote` (`GET /api/notes/{id}/suggestions`,
//! the `suggest_links` tool) and the `search_notes` tool's hybrid search.
//! C5 transfer (29c7ff8e) owned by C10 (e90fc75b).

use std::collections::HashSet;
use std::sync::{Arc, PoisonError, RwLock, Weak};

use octipus_models::content::Content;
use octipus_models::embed::{EmbedContext, EmbedHost, NO_EMBEDDING_MODEL, embed};
use octipus_models::image_lane::ModelRow;
use octipus_rag::{
    EmbeddingModel, IndexRequest, KnowledgeOwner, KnowledgeScope, SearchResult, SearchScope,
};
use serde_json::{Map, Value, json};
use sqlx::PgPool;

use crate::AppState;
use crate::install_host::InstallHost;
use crate::pipeline::Failure;
use crate::routes::notes_write::{Scope, notes_by_ids, text};

/// `NOTE_PURPOSES`.
pub(crate) const NOTE_PURPOSES: [&str; 2] = ["note", "lesson"];

static STATE: RwLock<Weak<AppState>> = RwLock::new(Weak::new());

/// The state whose install embeds notes; set by [`crate::router`].
///
/// ponytail: one install per process (the last router built wins); pass the
/// state down through the note service if a process ever serves two.
pub(crate) fn bind(state: &Arc<AppState>) {
    *STATE.write().unwrap_or_else(PoisonError::into_inner) = Arc::downgrade(state);
}

/// The install's services and the row bound to the `embedding` topic.
async fn bound() -> Result<(InstallHost, ModelRow), String> {
    let state = STATE
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .upgrade()
        .ok_or("no install state to embed notes with")?;
    let host = InstallHost::load(&state).await?;
    let row = host
        .topic_row("embedding")
        .await
        .ok_or_else(|| NO_EMBEDDING_MODEL.to_owned())?;
    Ok((host, row))
}

/// The `metadata` of a row in `index_backlog` that waits for an embedding model
/// that may read it, not for another attempt.
pub(crate) const REFUSED: &str = r#"{"refused": true}"#;

/// Why the bound embedding model may not read `content` at the level it has
/// now; `None`: it may, or there is no model to ask.
pub(crate) async fn refused(content: &Content) -> Option<String> {
    let (host, row) = bound().await.ok()?;
    host.may_embed(&row, content).await.err()
}

/// Removes the chunks of a document no embedding model may read now, when they
/// hold text it no longer has: deleted text must not stay findable.
pub(crate) async fn forget_outdated(
    db: &PgPool,
    owner: &KnowledgeOwner,
    purpose: &str,
    source: &str,
    text: &str,
    file_path: Option<&str>,
) -> Result<(), octipus_rag::Error> {
    if octipus_rag::is_outdated(db, source, text, file_path).await? {
        octipus_rag::delete_by_source(db, owner, purpose, source).await?;
    }
    Ok(())
}

/// Records the document `id` for the catch-up indexing; `refused`: until an
/// embedding model may read it, and why none may now.
pub(crate) async fn document_later(
    db: impl sqlx::PgExecutor<'_>,
    id: &str,
    (user, workspace): (&str, Option<&str>),
    purpose: &str,
    metadata: &Map<String, Value>,
    refused: Option<&str>,
) -> Result<(), sqlx::Error> {
    if let Some(why) = refused {
        tracing::info!(%why, document_id = id, "Document not indexed: its protection level keeps it from the embedding model (indexed once a local one is bound)");
    }
    sqlx::query(
        "INSERT INTO index_backlog (kind, source_id, owner_user_id, workspace_id, purpose, metadata, last_error)
         VALUES ('document', $1, $2::uuid, $3::uuid, $4, $5::jsonb || $6::jsonb, $7)
         ON CONFLICT (kind, source_id) DO UPDATE SET owner_user_id = EXCLUDED.owner_user_id,
           workspace_id = EXCLUDED.workspace_id, purpose = EXCLUDED.purpose, metadata = EXCLUDED.metadata,
           attempts = 0, last_error = EXCLUDED.last_error",
    )
    .bind(id)
    .bind(user)
    .bind(workspace)
    .bind(purpose)
    .bind(Value::Object(metadata.clone()).to_string())
    .bind(if refused.is_some() { REFUSED } else { "{}" })
    .bind(refused)
    .execute(db)
    .await
    .map(drop)
}

/// Whether the bound embedding model may read content of every level.
pub(crate) async fn reads_all() -> bool {
    bound().await.is_ok() && refused(&Content::of_level(None)).await.is_none()
}

/// The state bound by [`bind`].
pub(crate) fn bound_state() -> Option<Arc<AppState>> {
    STATE
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .upgrade()
}

/// `generateAbstracts`' model call: the `background` row of `ws` (never a CLI
/// agent) summarizing one chunk as install work billed to `user` in `ws`.
/// `None`: nothing bound, abstracts stay off as in Node. A model the
/// workspace sets but nobody can use is an error of the first chunk that
/// needs it, logged once: many turns index nothing. So is a chunk of
/// `content` that no model may summarize; a local model does it where the
/// level keeps the content from the bound one.
pub(crate) async fn summarizer(
    state: &Arc<AppState>,
    user: &str,
    ws: Option<&str>,
    content: Content,
) -> Option<Arc<octipus_tools::Summarize>> {
    use octipus_agent::ChatModel;
    use octipus_models::registry::{ModelRegistry, UsageCall};
    use octipus_models::{Message, Request, UsageOptions};
    let db = state.db().ok()?.clone();
    let registry = Arc::new(ModelRegistry::new(db.clone()));
    let found = octipus_memory::background::background_model(&db, user, ws).await;
    let logged = Arc::new(std::sync::Once::new());
    let unsummarized = move |why: &str| {
        logged.call_once(|| tracing::warn!(%why, "Chunks get no summaries"));
    };
    let row = match found {
        Ok(row) => row,
        Err(err) => {
            let why = err.to_string();
            return Some(Arc::new(move |_| {
                unsummarized(&why);
                let why = why.clone();
                Box::pin(async move { Err(why) })
            }));
        }
    };
    let row = row.filter(|r| r.provider != "cli" && !r.model_id.is_empty())?;
    let (state, user, ws) = (
        Arc::downgrade(state),
        user.to_owned(),
        ws.map(str::to_owned),
    );
    Some(Arc::new(move |text: String| {
        let (state, content, unsummarized) = (state.clone(), content.clone(), unsummarized.clone());
        let (row, registry, user, ws) =
            (row.clone(), Arc::clone(&registry), user.clone(), ws.clone());
        Box::pin(async move {
            // Per chunk: a turn's session can hold more than when it began.
            let state = state.upgrade().ok_or("front shut down")?;
            let (row, model) =
                crate::agent_host::KeyedProvider::for_job(&state, row, content, &user)
                    .await
                    .inspect_err(|why| unsummarized(why))?;
            let request = Request {
                model: row.model_id.clone(),
                messages: vec![
                    Message::system(octipus_rag::ABSTRACT_SYSTEM_PROMPT.to_owned()),
                    Message::user(text),
                ],
                user_id: Some(user.clone()).filter(|u| !u.is_empty()),
                ..Request::default()
            };
            let done = model.complete(&request).await.map_err(|e| e.message)?;
            if !user.is_empty() {
                let u = &done.usage;
                let logged = registry
                    .log_usage_with_cost(
                        &UsageCall {
                            user_id: &user,
                            model_name: &row.name,
                            input_tokens: u.input_tokens,
                            output_tokens: u.output_tokens,
                            provider: Some(&row.provider),
                            lookup_by_model_id: false,
                        },
                        UsageOptions {
                            cached_input_tokens: u.cache_read_tokens,
                            cache_creation_tokens: Some(u.cache_creation_tokens),
                            usage_available: Some(u.available),
                            workspace_id: ws,
                            funding: Some(row.job_funding()),
                            ..Default::default()
                        },
                    )
                    .await;
                if let Err(err) = logged {
                    tracing::error!(%err, "Usage persistence failed");
                }
            }
            Ok(done.content.trim().to_owned())
        })
            as std::pin::Pin<Box<dyn std::future::Future<Output = Result<String, String>> + Send>>
    }))
}

/// `metadata.embedPrefixes.<side>` of the bound row.
fn prefix(row: &ModelRow, side: &str) -> String {
    row.metadata
        .get("embedPrefixes")
        .and_then(|p| p.get(side))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

fn context(row: &ModelRow, user: &str, ws: Option<&str>, content: Content) -> EmbedContext {
    EmbedContext {
        content,
        model_config_name: Some(row.name.clone()),
        user_id: Some(user.to_owned()),
        workspace_id: ws.map(str::to_owned),
        ..EmbedContext::default()
    }
}

/// `EmbeddingService.generateEmbedding(text, 'document')` on the bound
/// `embedding` row: one vector, the row's document prefix applied. A remote
/// embedder is refused when the level of `content` keeps it on local models.
///
/// # Errors
/// No install state or embedding row ([`NO_EMBEDDING_MODEL`]), the refusal,
/// or the provider failed.
pub(crate) async fn embed_document(text: &str, content: Content) -> Result<Vec<f64>, String> {
    embed_side(text, "document", content).await
}

/// [`embed_document`] for a search query (`'query'` side, its prefix).
///
/// # Errors
/// As [`embed_document`].
pub(crate) async fn embed_query(text: &str, content: Content) -> Result<Vec<f64>, String> {
    embed_side(text, "query", content).await
}

async fn embed_side(text: &str, side: &str, content: Content) -> Result<Vec<f64>, String> {
    let (host, row) = bound().await?;
    let ctx = EmbedContext {
        model_config_name: Some(row.name.clone()),
        session_id: content.session().map(str::to_owned),
        content,
        ..EmbedContext::default()
    };
    let texts = [format!("{}{text}", prefix(&row, side))];
    embed(&host, &texts, Some(&row.model_id), &ctx)
        .await?
        .pop()
        .ok_or_else(|| "the embedding provider returned no vector".to_owned())
}

/// `getFileIndexer()` on the bound `embedding` row, embedding for `user`
/// in `ws` (usage is billed there). Abstracts as [`index_source`] makes
/// them: only with a non-CLI `background` row, short chunks only. For files
/// a user indexes outside any conversation, which carry no level.
///
/// # Errors
/// No install state or embedding row ([`NO_EMBEDDING_MODEL`]).
pub(crate) async fn file_indexer(
    user: &str,
    ws: Option<&str>,
) -> Result<octipus_tools::FileIndexer, String> {
    let (host, row) = bound().await?;
    let model = EmbeddingModel {
        model_id: row.model_id.clone(),
        document_prefix: prefix(&row, "document"),
        query_prefix: prefix(&row, "query"),
    };
    let ctx = context(&row, user, ws, Content::unprotected());
    let (doc, model_id) = (model.document_prefix.clone(), row.model_id.clone());
    let embedder: Arc<octipus_tools::BatchEmbedding> = Arc::new(move |texts: Vec<String>| {
        let (host, ctx, model_id) = (host.clone(), ctx.clone(), model_id.clone());
        let texts: Vec<String> = texts.iter().map(|t| format!("{doc}{t}")).collect();
        Box::pin(async move {
            match embed(&host, &texts, Some(&model_id), &ctx).await {
                Ok(v) => v.into_iter().map(Ok).collect(),
                Err(e) => texts.iter().map(|_| Err(e.clone())).collect(),
            }
        })
    });
    let summarize = match bound_state() {
        Some(state) => summarizer(&state, user, ws, Content::unprotected()).await,
        None => None,
    };
    Ok(octipus_tools::FileIndexer {
        model,
        embed: embedder,
        summarize,
    })
}

/// `indexChunks` after its `deleteChunks`: the note's non-empty body
/// chunked and embedded under `purpose`, with `{ title }` on every chunk.
/// The caller has removed the earlier chunks. `content`: what the note
/// carries ([`note_content`]).
///
/// # Errors
/// No install state or embedding row, or no chunk stored.
pub(crate) async fn index_note(
    db: &PgPool,
    note: &Value,
    purpose: &str,
    content: Content,
) -> Result<(), String> {
    let owner = KnowledgeOwner::User {
        owner_user_id: text(note, "userId").to_owned(),
        workspace_id: note
            .get("workspaceId")
            .and_then(Value::as_str)
            .map(str::to_owned),
    };
    let mut metadata = Map::new();
    metadata.insert(
        "title".into(),
        note.get("title").cloned().unwrap_or(Value::Null),
    );
    let source_id = format!("note:{}", text(note, "id"));
    index_source(
        db,
        &owner,
        purpose,
        &source_id,
        text(note, "body"),
        &metadata,
        None,
        content,
    )
    .await
}

/// What a stored note carries: the conversations its text came from, as its
/// saves recorded them, and the sessions a lesson lists. One an agent made
/// before they were recorded is unclear once that agent is gone too. A note
/// written by hand has none and no level.
pub(crate) async fn note_content(db: &PgPool, note: &Value) -> Content {
    // Origins, level, whether an agent made it, and that agent's conversation.
    type Origin = (Vec<String>, Option<i16>, bool, Option<String>);
    let frontmatter = note.get("frontmatter").unwrap_or(&Value::Null);
    let listed = frontmatter["sessions"]
        .as_array()
        .into_iter()
        .flatten()
        .chain(frontmatter.get("sessionId"))
        .filter_map(Value::as_str)
        .map(str::to_owned);
    let content = Content::written_in(listed);
    let stored: Result<Origin, _> = sqlx::query_as(
        "SELECT n.written_in::text[], n.written_level, coalesce(n.created_by_agent_id, '') <> '',
                (SELECT a.session_id::text FROM agents a WHERE a.id = n.created_by_agent_id)
           FROM notes n WHERE n.id::text = $1",
    )
    .bind(text(note, "id"))
    .fetch_one(db)
    .await;
    match stored {
        Ok((ids, level, by_agent, session)) => {
            match crate::protection_policy::written(ids, level) {
                Some(written) => content.and(written),
                None if !by_agent => content,
                None => content.and(
                    session.map_or_else(|| Content::of_level(None), |id| Content::written_in([id])),
                ),
            }
        }
        Err(err) => {
            tracing::warn!(%err, note_id = text(note, "id"), "Where a note comes from could not be read; it counts as unclear");
            Content::of_level(None)
        }
    }
}

/// `EmbeddingService.indexText(owner, purpose, sourceId, content, metadata, documentId)`
/// on the bound `embedding` row. The caller has removed the earlier chunks.
/// The level of `carries` decides which models read it.
///
/// # Errors
/// No install state or embedding row, or no chunk stored.
#[allow(clippy::too_many_arguments)] // the source's whole shape
pub(crate) async fn index_source(
    db: &PgPool,
    owner: &KnowledgeOwner,
    purpose: &str,
    source_id: &str,
    content: &str,
    metadata: &Map<String, Value>,
    document_id: Option<&str>,
    carries: Content,
) -> Result<(), String> {
    index_request(
        db,
        IndexRequest {
            owner,
            purpose,
            source_id,
            content,
            metadata: Some(metadata),
            document_id,
            repo_id: None,
        },
        carries,
    )
    .await
}

pub(crate) async fn index_request(
    db: &PgPool,
    request: IndexRequest<'_>,
    carries: Content,
) -> Result<(), String> {
    let (host, row) = bound().await?;
    let (user, ws) = match request.owner {
        KnowledgeOwner::User {
            owner_user_id,
            workspace_id,
        } => (owner_user_id.as_str(), workspace_id.as_deref()),
        KnowledgeOwner::Product => ("", None),
    };
    let model = EmbeddingModel {
        model_id: row.model_id.clone(),
        document_prefix: prefix(&row, "document"),
        query_prefix: prefix(&row, "query"),
    };
    let ctx = context(&row, user, ws, carries.clone());
    let (embedder, doc, model_id) = (
        host.clone(),
        model.document_prefix.clone(),
        row.model_id.clone(),
    );
    let stored =
        octipus_rag::index_text(db, &request, &model, move |texts: Vec<String>| async move {
            let texts: Vec<String> = texts.iter().map(|t| format!("{doc}{t}")).collect();
            match embed(&embedder, &texts, Some(&model_id), &ctx).await {
                Ok(v) => v.into_iter().map(Ok).collect(),
                Err(e) => texts.iter().map(|_| Err(e.clone())).collect(),
            }
        })
        .await
        .map_err(|e| e.to_string())?;
    // `generateAbstracts`, opt-in by a non-CLI `background` row; Node does not wait.
    let summarize = match bound_state() {
        Some(state) => summarizer(&state, user, ws, carries).await,
        None => None,
    };
    if let Some(summarize) = summarize {
        let db = db.clone();
        tokio::spawn(async move {
            octipus_rag::generate_abstracts(&db, &stored, |text| {
                let summarize = summarize.clone();
                async move { summarize(text).await }
            })
            .await;
        });
    }
    Ok(())
}

/// `EmbeddingService.hybridSearch(knowledge, query, limit, NOTE_PURPOSES,
/// 0.6, min_similarity)`: keyword-only when the query cannot be embedded, or
/// may not be sent to the embedder at the level it `carries`.
///
/// # Errors
/// A failed search query.
#[allow(clippy::too_many_arguments)] // `hybridSearch`'s own arguments
pub(crate) async fn hybrid(
    db: &PgPool,
    knowledge: &KnowledgeScope,
    query: &str,
    limit: i64,
    min_similarity: f64,
    skip_access: bool,
    carries: Content,
) -> Result<Vec<SearchResult>, String> {
    let (user, ws) = match knowledge {
        KnowledgeScope::Personal {
            user_id,
            workspace_id,
        } => (user_id.as_str(), workspace_id.as_deref()),
        KnowledgeScope::Space { workspace_id, .. } => ("", Some(workspace_id.as_str())),
        KnowledgeScope::Install => ("", None),
    };
    let vector = match bound().await {
        Ok((host, row)) => {
            let text = format!("{}{query}", prefix(&row, "query"));
            embed(
                &host,
                &[text],
                Some(&row.model_id),
                &context(&row, user, ws, carries),
            )
            .await
            .and_then(|v| {
                v.into_iter()
                    .next()
                    .filter(|v| !v.is_empty())
                    .ok_or_else(|| {
                        format!(
                            "Embedding provider returned empty vector for model {}",
                            row.model_id
                        )
                    })
            })
        }
        Err(e) => Err(e),
    }
    .inspect_err(|err| {
        tracing::warn!(%err, "Hybrid search: embedding failed, falling back to keyword-only (FTS)");
    })
    .ok();
    let purposes: Vec<String> = NOTE_PURPOSES.iter().map(|p| (*p).to_owned()).collect();
    let scope = SearchScope {
        skip_access,
        ..SearchScope::default()
    };
    octipus_rag::hybrid_search(
        db,
        knowledge,
        query,
        vector.as_deref(),
        limit,
        &purposes,
        0.6,
        min_similarity,
        &scope,
    )
    .await
    .map_err(|e| e.to_string())
}

/// `entityRefFromSourceId` for a note: `note:<36 hex-or-dash>`.
fn note_ref(source_id: &str) -> Option<&str> {
    source_id
        .strip_prefix("note:")
        .filter(|id| id.len() == 36 && id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-'))
}

/// `suggestForNote(scope, note, limit)` once the capability is configured:
/// the scope's notes semantically near `note`, not linked from it, not
/// itself. A failed search is no suggestion (logged), as Node's.
///
/// # Errors
/// A failed link or note query.
pub(crate) async fn suggest(
    db: &PgPool,
    s: Scope<'_>,
    note: &Value,
    limit: usize,
    carries: Content,
) -> Result<Vec<Value>, Failure> {
    let carries = carries.and(note_content(db, note).await);
    let id = text(note, "id");
    let linked: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT k.to_id::text FROM knowledge_links k WHERE {}
               AND k.from_type = 'note' AND k.from_id = $3::uuid AND k.to_id IS NOT NULL
               AND ($2::uuid IS NULL OR k.workspace_id = $2::uuid OR k.workspace_id IS NULL)",
        crate::routes::notes_write::K_PERSONAL
    )))
    .bind(s.user)
    .bind(s.ws)
    .bind(id)
    .fetch_all(db)
    .await?;
    let mut excluded: HashSet<String> = linked.into_iter().collect();
    excluded.insert(id.to_owned());
    // `.slice(0, 2000)`: UTF-16 units.
    let units: Vec<u16> = format!("{}\n{}", text(note, "title"), text(note, "body"))
        .encode_utf16()
        .take(2000)
        .collect();
    let query = String::from_utf16_lossy(&units);
    let knowledge = KnowledgeScope::Personal {
        user_id: s.user.to_owned(),
        workspace_id: s.ws.map(str::to_owned),
    };
    let limit_i = i64::try_from(limit.saturating_mul(4)).unwrap_or(i64::MAX);
    let hits = match hybrid(db, &knowledge, &query, limit_i, 0.3, true, carries).await {
        Ok(hits) => hits,
        Err(err) => {
            tracing::warn!(%err, note_id = id, "Link suggestions unavailable (no embedding model?)");
            return Ok(vec![]);
        }
    };
    let ids: Vec<String> = hits
        .iter()
        .filter_map(|h| note_ref(&h.source_id).map(str::to_owned))
        .collect();
    let visible: HashSet<String> = notes_by_ids(db, s, &ids)
        .await?
        .iter()
        .map(|n| text(n, "id").to_owned())
        .collect();
    let mut out = vec![];
    for hit in &hits {
        let Some(nid) = note_ref(&hit.source_id) else {
            continue;
        };
        if !visible.contains(nid) || !excluded.insert(nid.to_owned()) {
            continue;
        }
        let mut item = json!({ "type": "note", "id": nid });
        if let Some(title) = hit.metadata.get("title").filter(|t| !t.is_null()) {
            item["title"] = title.clone();
        }
        item["similarity"] = json!(round3(hit.similarity));
        out.push(item);
        if out.len() >= limit {
            break;
        }
    }
    Ok(out)
}

/// `Number(x.toFixed(3))`.
pub(crate) fn round3(x: f64) -> f64 {
    fixed3(x).parse().unwrap_or(x)
}

/// `x.toFixed(3)`.
pub(crate) fn fixed3(x: f64) -> String {
    format!("{x:.3}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn note_refs_and_rounding() {
        assert_eq!(
            note_ref("note:0b9e0010-1111-2222-3333-444455556666"),
            Some("0b9e0010-1111-2222-3333-444455556666")
        );
        assert_eq!(note_ref("note:short"), None);
        assert_eq!(
            note_ref("document:0b9e0010-1111-2222-3333-444455556666"),
            None
        );
        assert!((round3(0.123_56) - 0.124).abs() < f64::EPSILON);
        assert_eq!(fixed3(0.5), "0.500");
    }
}
