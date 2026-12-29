//! Writing to the knowledge base (src/core/rag/embeddings.ts): `store`,
//! `indexText` / `indexStructured`, the L0 abstracts, the heading chain of a
//! chunk (`getAncestorHeadings`) and `hasReadableRows`.
//!
//! The model calls stay with the caller, as for the searches: indexing takes
//! the embedding model's identity and a batch embedder (Node's `embedBatch`,
//! one result per text in order), abstracts take a summariser. The
//! `embedding` capability check (`requireCapability`) and the abstract
//! model's resolution (topic `background`, CLI models skipped) are the
//! caller's too.

use std::future::Future;

use serde::Serialize;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Postgres, QueryBuilder, Row};

use crate::Error;
use crate::chunker::{
    SOFT_MAX_CHARS, chunk_markdown, chunk_text, js_len, js_prefix, looks_like_markdown,
};
use crate::scope::{KnowledgeScope, PRODUCT_DOCS_SOURCE, push_read_predicate};
use crate::search::{NOT_ARCHIVED, vector_literal};

/// Node's `KnowledgeOwner`: whose rows a write creates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KnowledgeOwner {
    /// A user, in a workspace or at user level (`workspace_id` `None`).
    User {
        owner_user_id: String,
        workspace_id: Option<String>,
    },
    /// The product documentation corpus (no user, no workspace).
    Product,
}

/// The embedding model a vector came from (`resolveModel`): the registry
/// id and its configured retrieval prefixes. Node stores model `unknown`
/// without prefixes when the model cannot be resolved.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EmbeddingModel {
    pub model_id: String,
    pub document_prefix: String,
    pub query_prefix: String,
}

impl EmbeddingModel {
    /// `buildEmbeddingVersion(model, dimension, embedPrefixTag(prefixes))`.
    #[must_use]
    pub fn version(&self, dimension: usize) -> String {
        format!(
            "{}/{dimension}{}",
            self.model_id,
            embed_prefix_tag(&self.document_prefix, &self.query_prefix)
        )
    }
}

/// `sha256Hex`: hex SHA-256 of the UTF-8 text.
#[must_use]
pub fn sha256_hex(content: &str) -> String {
    use std::fmt::Write;
    Sha256::digest(content.as_bytes())
        .iter()
        .fold(String::new(), |mut hex, b| {
            let _ = write!(hex, "{b:02x}");
            hex
        })
}

/// `embedPrefixTag`: `+p` and 8 hex digits identifying a prefix pair, `""` without prefixes.
#[must_use]
pub fn embed_prefix_tag(document: &str, query: &str) -> String {
    if document.is_empty() && query.is_empty() {
        return String::new();
    }
    let hash = sha256_hex(&format!("{document}\u{0}{query}"));
    format!("+p{}", &hash[..8])
}

/// `store`'s optional hierarchy fields.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Structural {
    pub parent_chunk_id: Option<String>,
    pub section_path: Option<Vec<String>>,
    pub heading_level: Option<i16>,
    pub doc_id: Option<String>,
}

/// `store`: insert one chunk, or on the dedup key (purpose, source,
/// content hash, owner) refresh the existing row's verification time,
/// repo and metadata. Returns the row id either way.
///
/// # Errors
/// An invalid vector, or the database's error.
#[allow(clippy::too_many_arguments)] // Node's signature
pub async fn store(
    db: &PgPool,
    owner: &KnowledgeOwner,
    purpose: &str,
    source_id: &str,
    content: &str,
    embedding: &[f64],
    metadata: &Map<String, Value>,
    structural: &Structural,
    repo_id: Option<&str>,
    model: &EmbeddingModel,
) -> Result<String, Error> {
    let vector = vector_literal(embedding)?;
    let (user_id, workspace_id) = match owner {
        KnowledgeOwner::Product => (None, None),
        KnowledgeOwner::User {
            owner_user_id,
            workspace_id,
        } => (Some(owner_user_id.as_str()), workspace_id.as_deref()),
    };
    let id: String = sqlx::query_scalar(
        "INSERT INTO embeddings (source_id, content, embedding, model, user_id, workspace_id, repo_id,
             metadata, purpose, content_sha256, embedding_version, parent_chunk_id, section_path,
             heading_level, doc_id, last_verified_at)
         VALUES ($1, $2, $3::vector, $4, $5::uuid, $6::uuid, $7::uuid, $8::jsonb, $9, $10, $11,
             $12::uuid, $13::text[], $14, $15::uuid, now())
         ON CONFLICT (purpose, source_id, content_sha256, user_id, workspace_id) DO UPDATE
         SET last_verified_at = now(), repo_id = excluded.repo_id, metadata = excluded.metadata
         RETURNING id::text",
    )
    .bind(source_id)
    .bind(content)
    .bind(vector)
    .bind(&model.model_id)
    .bind(user_id)
    .bind(workspace_id)
    .bind(repo_id)
    .bind(Value::Object(metadata.clone()).to_string())
    .bind(purpose)
    .bind(sha256_hex(content))
    .bind(model.version(embedding.len()))
    .bind(structural.parent_chunk_id.as_deref())
    .bind(structural.section_path.as_deref())
    .bind(structural.heading_level)
    .bind(structural.doc_id.as_deref())
    .fetch_one(db)
    .await?;
    Ok(id)
}

/// `deleteBySource(owner, purpose, sourceId)`: the owner's rows of one
/// source (`ownerPredicate(owner, { exactWorkspace: false })`: a space's
/// rows or the owner's personal ones), the number deleted.
///
/// # Errors
/// The database's error.
pub async fn delete_by_source(
    db: &PgPool,
    owner: &KnowledgeOwner,
    purpose: &str,
    source_id: &str,
) -> Result<u64, Error> {
    let mut qb = QueryBuilder::<Postgres>::new("DELETE FROM embeddings WHERE purpose = ");
    qb.push_bind(purpose.to_owned())
        .push(" AND source_id = ")
        .push_bind(source_id.to_owned())
        .push(" AND ");
    match owner {
        KnowledgeOwner::Product => crate::scope::push_product_docs(&mut qb),
        KnowledgeOwner::User {
            owner_user_id,
            workspace_id,
        } => {
            qb.push("(user_id = ")
                .push_bind(owner_user_id.clone())
                .push("::uuid");
            if let Some(ws) = workspace_id {
                qb.push(" AND (workspace_id = ")
                    .push_bind(ws.clone())
                    .push("::uuid OR ")
                    .push(crate::scope::NOT_IN_SPACE)
                    .push(")");
            } else {
                qb.push(" AND ").push(crate::scope::NOT_IN_SPACE);
            }
            qb.push(")");
        }
    }
    Ok(qb.build().execute(db).await?.rows_affected())
}

/// What `index_text` indexes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexRequest<'a> {
    pub owner: &'a KnowledgeOwner,
    pub purpose: &'a str,
    pub source_id: &'a str,
    pub content: &'a str,
    /// Copied onto every chunk with `chunkIndex`, `totalChunks`, `originalLength`;
    /// its `filePath` picks the chunker.
    pub metadata: Option<&'a Map<String, Value>>,
    pub document_id: Option<&'a str>,
    pub repo_id: Option<&'a str>,
}

/// The chunks a successful `index_text` stored, in chunk order, for
/// `generate_abstracts` (Node starts that itself, fire-and-forget).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Indexed {
    pub ids: Vec<String>,
    pub texts: Vec<String>,
}

/// A chunk to store: (content, parent index, section path, heading level);
/// flat chunks have no structure.
type Planned = (String, Option<usize>, Option<Vec<String>>, Option<i16>);

/// Structural chunks when the content looks like Markdown, else flat ones.
fn plan_chunks(content: &str, file_path: Option<&str>) -> Vec<Planned> {
    if looks_like_markdown(content, file_path) {
        chunk_markdown(content)
            .into_iter()
            .map(|c| {
                let path = (!c.section_path.is_empty()).then_some(c.section_path);
                (
                    c.content,
                    c.parent_index,
                    path,
                    Some(i16::from(c.heading_level)),
                )
            })
            .collect()
    } else {
        chunk_text(content, SOFT_MAX_CHARS)
            .into_iter()
            .map(|c| (c, None, None, None))
            .collect()
    }
}

/// Whether a stored chunk of `source_id` holds text that `content` no longer
/// has: indexed again, `content` would not have that chunk.
///
/// # Errors
/// The database error.
pub async fn is_outdated(
    db: &PgPool,
    source_id: &str,
    content: &str,
    file_path: Option<&str>,
) -> Result<bool, Error> {
    let stored: Vec<String> =
        sqlx::query_scalar("SELECT content FROM embeddings WHERE source_id = $1")
            .bind(source_id)
            .fetch_all(db)
            .await?;
    let now: std::collections::HashSet<String> = plan_chunks(content, file_path)
        .into_iter()
        .map(|c| c.0)
        .collect();
    Ok(stored.iter().any(|c| !now.contains(c)))
}

/// Whether `error` came from the document being deleted while it is indexed.
async fn is_gone(db: &PgPool, req: &IndexRequest<'_>, error: &Error) -> bool {
    let (Some(id), Error::Db(sqlx::Error::Database(e))) = (req.document_id, error) else {
        return false;
    };
    e.is_foreign_key_violation()
        && sqlx::query_scalar("SELECT NOT EXISTS (SELECT 1 FROM documents WHERE id = $1::uuid)")
            .bind(id)
            .fetch_one(db)
            .await
            .unwrap_or(false)
}

/// `indexText`: chunk `content` (structurally when it looks like Markdown,
/// else flat), embed every chunk in one `embed` call (one result per text,
/// in order) and store them in order, each structural child linked to its
/// parent's row. A document deleted meanwhile is left out, without an error.
/// A chunk whose embedding or insert fails is skipped and
/// logged; when every chunk fails the first failure is returned.
///
/// # Errors
/// `CodeFileNotIndexable` for purpose `code` (raw code is never indexed);
/// `IndexFailed` when no chunk was stored.
pub async fn index_text<F, Fut>(
    db: &PgPool,
    req: &IndexRequest<'_>,
    model: &EmbeddingModel,
    embed: F,
) -> Result<Indexed, Error>
where
    F: FnOnce(Vec<String>) -> Fut,
    Fut: Future<Output = Vec<Result<Vec<f64>, String>>>,
{
    let file_path = req
        .metadata
        .and_then(|m| m.get("filePath"))
        .and_then(Value::as_str);
    if req.purpose == "code" {
        return Err(Error::CodeFileNotIndexable(
            file_path.unwrap_or(req.source_id).to_owned(),
        ));
    }
    let planned = plan_chunks(req.content, file_path);
    if planned.is_empty() {
        return Ok(Indexed::default());
    }

    let total = planned.len();
    let mut vectors = embed(planned.iter().map(|p| p.0.clone()).collect())
        .await
        .into_iter();
    let mut inserted: Vec<Option<String>> = vec![None; total];
    let mut out = Indexed::default();
    let mut errors: Vec<(usize, String)> = Vec::new();
    for (i, (content, parent, section_path, heading_level)) in planned.into_iter().enumerate() {
        let mut metadata = req.metadata.cloned().unwrap_or_default();
        metadata.insert("chunkIndex".into(), i.into());
        metadata.insert("totalChunks".into(), total.into());
        metadata.insert("originalLength".into(), js_len(req.content).into());
        let structural = Structural {
            parent_chunk_id: parent.and_then(|p| inserted[p].clone()),
            section_path,
            heading_level,
            doc_id: req.document_id.map(str::to_owned),
        };
        let result = match vectors.next() {
            Some(Ok(v)) => match store(
                db,
                req.owner,
                req.purpose,
                req.source_id,
                &content,
                &v,
                &metadata,
                &structural,
                req.repo_id,
                model,
            )
            .await
            {
                Err(e) if is_gone(db, req, &e).await => {
                    // Its passages went with it.
                    tracing::info!(
                        source_id = req.source_id,
                        "Not indexed: the document was deleted meanwhile"
                    );
                    return Ok(Indexed::default());
                }
                stored => stored.map_err(|e| e.to_string()),
            },
            Some(Err(e)) => Err(e),
            None => Err(format!(
                "Embedding provider returned no vector for chunk {i} (model {})",
                model.model_id
            )),
        };
        match result {
            Ok(id) => {
                inserted[i] = Some(id.clone());
                out.ids.push(id);
                out.texts.push(content);
            }
            Err(message) => {
                tracing::error!(purpose = req.purpose, source_id = req.source_id, chunk = i, total_chunks = total, %message, "Failed to index chunk");
                errors.push((i, message));
            }
        }
    }

    if out.ids.is_empty() {
        if let Some((chunk, message)) = errors.first() {
            return Err(Error::IndexFailed(format!(
                "Indexing failed for all {} chunk(s) of {}:{}. First error (chunk {chunk}): {message}",
                errors.len(),
                req.purpose,
                req.source_id
            )));
        }
    } else if !errors.is_empty() {
        tracing::warn!(
            purpose = req.purpose,
            source_id = req.source_id,
            stored = out.ids.len(),
            failed = errors.len(),
            total_chunks = total,
            "Partial indexing: some chunks failed"
        );
    }
    Ok(out)
}

/// The system prompt of an L0 abstract request.
pub const ABSTRACT_SYSTEM_PROMPT: &str = "Summarize the following text in 1-2 sentences. Be concise and factual. Output only the summary.";

/// `generateAbstracts`: a chunk under 200 characters is its own abstract
/// (its first 150); a longer one gets `summarize(first 2000 characters)`,
/// cut to 500 (the request: `ABSTRACT_SYSTEM_PROMPT`, then the text as the
/// user message). Failures are logged and skipped, never returned.
pub async fn generate_abstracts<F, Fut>(db: &PgPool, indexed: &Indexed, summarize: F)
where
    F: Fn(String) -> Fut,
    Fut: Future<Output = Result<String, String>>,
{
    for (id, content) in indexed.ids.iter().zip(&indexed.texts) {
        let abstract_text = if js_len(content) < 200 {
            js_prefix(content, 150)
        } else {
            match summarize(js_prefix(content, 2000)).await {
                Ok(summary) if !summary.is_empty() => js_prefix(&summary, 500),
                Ok(_) => continue,
                Err(err) => {
                    tracing::debug!(%err, id, "Abstract generation failed for chunk");
                    continue;
                }
            }
        };
        if let Err(err) = sqlx::query("UPDATE embeddings SET abstract = $1 WHERE id = $2::uuid")
            .bind(abstract_text)
            .bind(id)
            .execute(db)
            .await
        {
            tracing::debug!(%err, id, "Abstract generation failed for chunk");
        }
    }
}

/// One ancestor of `ancestor_headings`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AncestorHeading {
    pub id: String,
    pub content: String,
    pub heading_level: Option<i16>,
    pub section_path: Option<Vec<String>>,
}

/// `getAncestorHeadings`: the parent chain of a chunk readable in `scope`,
/// root first, the chunk itself left out; at most 31 ancestors (a corrupt
/// cycle cannot loop). The chain stops at the first row the scope cannot read.
///
/// # Errors
/// The database's error (a `chunk_id` that is not a UUID included).
pub async fn ancestor_headings(
    db: &PgPool,
    scope: &KnowledgeScope,
    chunk_id: &str,
) -> Result<Vec<AncestorHeading>, Error> {
    let mut out = Vec::new();
    let mut current = Some(chunk_id.to_owned());
    for depth in 0..32 {
        let Some(cursor) = current.take() else { break };
        let mut qb: QueryBuilder<Postgres> = QueryBuilder::new(
            "SELECT id::text AS id, parent_chunk_id::text AS parent, content, heading_level, section_path FROM embeddings WHERE id = ",
        );
        qb.push_bind(cursor).push("::uuid AND ");
        push_read_predicate(&mut qb, scope);
        qb.push(" LIMIT 1");
        let Some(row) = qb.build().fetch_optional(db).await? else {
            break;
        };
        if depth > 0 {
            out.push(AncestorHeading {
                id: row.try_get("id")?,
                content: row.try_get("content")?,
                heading_level: row.try_get("heading_level")?,
                section_path: row.try_get("section_path")?,
            });
        }
        current = row.try_get("parent")?;
    }
    out.reverse();
    Ok(out)
}

/// `hasReadableRows`: whether `scope` may read any row of `purposes` (the
/// product docs only unless excluded), an archived note's rows not counted.
///
/// # Errors
/// The database's error.
pub async fn has_readable_rows(
    db: &PgPool,
    scope: &KnowledgeScope,
    purposes: &[String],
    exclude_product_docs: bool,
) -> Result<bool, Error> {
    if purposes.is_empty() {
        return Ok(false);
    }
    let mut qb: QueryBuilder<Postgres> = QueryBuilder::new("SELECT 1 FROM embeddings WHERE ");
    push_read_predicate(&mut qb, scope);
    qb.push(" AND purpose IN (");
    let mut sep = qb.separated(", ");
    for p in purposes {
        sep.push_bind(p.clone());
    }
    qb.push(")");
    if exclude_product_docs {
        qb.push(" AND metadata->>'source' IS DISTINCT FROM ")
            .push_bind(PRODUCT_DOCS_SOURCE);
    }
    qb.push(" AND ").push(NOT_ARCHIVED).push(" LIMIT 1");
    Ok(qb.build().fetch_optional(db).await?.is_some())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedding_version_like_node() {
        let plain = EmbeddingModel {
            model_id: "nomic".into(),
            ..EmbeddingModel::default()
        };
        assert_eq!(plain.version(768), "nomic/768");
        assert_eq!(
            embed_prefix_tag("a", "b"),
            format!("+p{}", &sha256_hex("a\u{0}b")[..8])
        );
        assert_eq!(
            sha256_hex("abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
