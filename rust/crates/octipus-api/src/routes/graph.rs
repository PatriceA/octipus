//! `GET /api/graph` and `GET /api/graph/canvas` (src/api/routes/graph.ts):
//! the caller's personal note graph, globally or as the neighbourhood of one
//! entity (`KnowledgeGraph.traverse`, src/core/knowledge/graph.ts), and the
//! JSON Canvas projection of a neighbourhood (`CanvasBuilder`,
//! src/core/knowledge/canvas.ts).
//!
//! Reads only, no Node cache (consistency audit: NATIVE-SAFE). Node's queries
//! have no `ORDER BY`; these run the same statements, so rows come back in the
//! same heap order. Handed to Node (`to_node`): a repeated query key (Elysia
//! makes it an array, a 422) and an `entryId` that is not a canonical uuid
//! (Postgres answers it with an error Node passes on).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use axum::Extension;
use axum::extract::{RawQuery, State};
use serde_json::{Map, Value, json};
use sqlx::PgPool;

use super::notifications::{js_parse_int, query_map};
use crate::AppState;
use crate::pipeline::workspace::is_uuid;
use crate::pipeline::{Failure, Principal, Reply};

/// `notInSharedWorkspace(column)`.
const PERSONAL: &str = "(workspace_id IS NULL OR EXISTS (SELECT 1 FROM workspaces pw WHERE pw.id = workspace_id AND pw.kind = 'personal'))";

/// The traversal's node cap (`maxNodes`, default 200).
const MAX_NODES: usize = 200;

/// Whether Node answers this request (see the module comment).
pub(crate) fn to_node(raw: Option<&str>) -> bool {
    let pairs = serde_urlencoded::from_str::<Vec<(String, String)>>(raw.unwrap_or_default())
        .unwrap_or_default();
    let mut seen = HashSet::new();
    pairs
        .iter()
        .any(|(k, v)| !seen.insert(k.clone()) || (k == "entryId" && !is_uuid(v)))
}

/// `Math.min(5, Math.max(1, Number.isFinite(parsed) ? parsed : fallback))`.
fn hops(raw: Option<&String>, fallback: f64) -> usize {
    let parsed = js_parse_int(raw.map_or(if fallback > 1.0 { "2" } else { "1" }, String::as_str))
        .unwrap_or(fallback);
    // ponytail: clamped to 1..=5 first, so the cast is exact.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let h = parsed.clamp(1.0, 5.0) as usize;
    h
}

/// One `knowledge_links` row, as the traversal needs it.
#[derive(Clone)]
struct Edge {
    id: String,
    from_type: String,
    from_id: String,
    to_type: Option<String>,
    to_id: Option<String>,
    to_ref: String,
    link_type: String,
    origin: String,
}

type EdgeRow = (
    String,
    String,
    String,
    Option<String>,
    Option<String>,
    String,
    String,
    String,
);

impl From<EdgeRow> for Edge {
    fn from(r: EdgeRow) -> Self {
        Self {
            id: r.0,
            from_type: r.1,
            from_id: r.2,
            to_type: r.3,
            to_id: r.4,
            to_ref: r.5,
            link_type: r.6,
            origin: r.7,
        }
    }
}

/// `edgeView` of graph.ts.
fn edge_view(e: &Edge) -> Value {
    json!({
        "id": e.id,
        "from": { "type": e.from_type, "id": e.from_id },
        "to": match (&e.to_type, &e.to_id) {
            (Some(t), Some(id)) => json!({ "type": t, "id": id }),
            _ => Value::Null,
        },
        "toRef": e.to_ref,
        "linkType": e.link_type,
        "origin": e.origin,
        "resolved": e.to_id.is_some(),
    })
}

const EDGE_COLS: &str =
    "id::text, from_type, from_id::text, to_type, to_id::text, to_ref, link_type, origin";

/// `outgoingForIds` / `backlinksForIds` for one entity type.
async fn edges_for(
    db: &PgPool,
    user_id: &str,
    side: &str,
    entity_type: &str,
    ids: &[String],
) -> Result<Vec<Edge>, Failure> {
    let (type_col, id_col) = if side == "out" {
        ("from_type", "from_id")
    } else {
        ("to_type", "to_id")
    };
    let sql = format!(
        "SELECT {EDGE_COLS} FROM knowledge_links WHERE user_id = $1::uuid AND {PERSONAL} AND {type_col} = $2 AND {id_col} = ANY($3::uuid[])"
    );
    let rows: Vec<EdgeRow> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(user_id)
        .bind(entity_type)
        .bind(ids)
        .fetch_all(db)
        .await?;
    Ok(rows.into_iter().map(Edge::from).collect())
}

/// `KnowledgeGraph.traverse(userId, [entry], { hops, direction: 'both' })`:
/// the reached `(type, id)` refs in order and the edges that reached them.
async fn traverse(
    db: &PgPool,
    user_id: &str,
    entry: (&str, &str),
    hops: usize,
) -> Result<(Vec<(String, String)>, Vec<Edge>), Failure> {
    let key = |t: &str, id: &str| format!("{t}:{id}");
    let mut visited: HashSet<String> = HashSet::from([key(entry.0, entry.1)]);
    let mut reached = Vec::new();
    let mut edges: Vec<Edge> = Vec::new();
    let mut seen_edges = HashSet::new();
    let mut frontier = vec![(entry.0.to_owned(), entry.1.to_owned())];
    for depth in 0..hops {
        if frontier.is_empty() {
            break;
        }
        // Grouped by type in first-seen order, like the Map in graph.ts.
        let mut by_type: Vec<(String, Vec<String>)> = Vec::new();
        for (t, id) in &frontier {
            match by_type.iter_mut().find(|(k, _)| k == t) {
                Some((_, ids)) => ids.push(id.clone()),
                None => by_type.push((t.clone(), vec![id.clone()])),
            }
        }
        let mut level = Vec::new();
        for (t, ids) in &by_type {
            level.extend(
                edges_for(db, user_id, "out", t, ids)
                    .await?
                    .into_iter()
                    .map(|e| (e, true)),
            );
            level.extend(
                edges_for(db, user_id, "in", t, ids)
                    .await?
                    .into_iter()
                    .map(|e| (e, false)),
            );
        }
        let mut next = Vec::new();
        for (edge, out) in level {
            let neighbour = if out {
                match (&edge.to_type, &edge.to_id) {
                    (Some(t), Some(id)) => (t.clone(), id.clone()),
                    _ => continue, // ghost edge: not traversable
                }
            } else {
                (edge.from_type.clone(), edge.from_id.clone())
            };
            if !visited.insert(key(&neighbour.0, &neighbour.1)) {
                continue;
            }
            reached.push(neighbour.clone());
            if seen_edges.insert(edge.id.clone()) {
                edges.push(edge);
            }
            next.push(neighbour);
            if reached.len() > MAX_NODES {
                return Err(Failure::internal(format!(
                    "Knowledge graph traversal exceeded maxNodes={MAX_NODES} from 1 entry node(s) at depth {}",
                    depth + 1
                )));
            }
        }
        frontier = next;
    }
    Ok((reached, edges))
}

type NoteRow = (String, String, String, Option<String>);

fn note_node(n: &NoteRow) -> Value {
    json!({ "type": "note", "id": n.0, "slug": n.1, "label": n.2, "kind": n.3 })
}

/// `GET /api/graph?entryType&entryId&hops`.
pub(crate) async fn graph(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    RawQuery(raw): RawQuery,
) -> Result<Reply, Failure> {
    let Some(user) = principal.user.as_ref() else {
        return Ok(super::runs::unauthenticated());
    };
    let db = state.db()?;
    let q = query_map(raw.as_deref());
    let entry_type = q.get("entryType").filter(|s| !s.is_empty());
    let entry_id = q.get("entryId").filter(|s| !s.is_empty());
    if let (Some(entry_type), Some(entry_id)) = (entry_type, entry_id) {
        let (reached, edges) = traverse(
            db,
            &user.id,
            (entry_type, entry_id),
            hops(q.get("hops"), 2.0),
        )
        .await?;
        let mut ids = vec![entry_id.clone()];
        for (_, id) in reached {
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
        let sql = format!(
            "SELECT id::text, slug, title, note_kind FROM notes WHERE user_id = $1::uuid AND {PERSONAL} AND id = ANY($2::uuid[]) AND archived_at IS NULL"
        );
        let notes: Vec<NoteRow> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
            .bind(&user.id)
            .bind(&ids)
            .fetch_all(db)
            .await?;
        return Ok(Reply::ok(json!({
            "nodes": notes.iter().map(note_node).collect::<Vec<_>>(),
            "edges": edges.iter().map(edge_view).collect::<Vec<_>>(),
            "center": { "type": entry_type, "id": entry_id },
        })));
    }
    let sql = format!(
        "SELECT id::text, slug, title, note_kind FROM notes WHERE user_id = $1::uuid AND {PERSONAL} AND archived_at IS NULL LIMIT 2000"
    );
    let notes: Vec<NoteRow> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(&user.id)
        .fetch_all(db)
        .await?;
    let sql = format!(
        "SELECT {EDGE_COLS} FROM knowledge_links WHERE user_id = $1::uuid AND {PERSONAL} AND to_id IS NOT NULL LIMIT 5000"
    );
    let edges: Vec<EdgeRow> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(&user.id)
        .fetch_all(db)
        .await?;
    Ok(Reply::ok(json!({
        "nodes": notes.iter().map(note_node).collect::<Vec<_>>(),
        "edges": edges.into_iter().map(|r| edge_view(&Edge::from(r))).collect::<Vec<_>>(),
    })))
}

const NODE_W: i64 = 240;
const NODE_H: i64 = 80;
const RING: f64 = 360.0;

/// `GET /api/graph/canvas?entryType&entryId&hops`: `CanvasBuilder.fromNeighbourhood`.
pub(crate) async fn canvas(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    RawQuery(raw): RawQuery,
) -> Result<Reply, Failure> {
    let Some(user) = principal.user.as_ref() else {
        return Ok(super::runs::unauthenticated());
    };
    let q = query_map(raw.as_deref());
    let (Some(entry_type), Some(entry_id)) = (q.get("entryType"), q.get("entryId")) else {
        return Err(Failure::Validation(
            "query: entryType and entryId are required".into(),
        ));
    };
    let db = state.db()?;
    let (reached, edges) = traverse(
        db,
        &user.id,
        (entry_type, entry_id),
        hops(q.get("hops"), 1.0),
    )
    .await?;
    let refs: Vec<(String, String)> = std::iter::once((entry_type.clone(), entry_id.clone()))
        .chain(reached)
        .collect();
    // Labels: `NoteRepository.getByIds(userId, ids)` (archived notes included).
    let note_ids: Vec<String> = refs
        .iter()
        .filter(|(t, id)| t == "note" && is_uuid(id))
        .map(|(_, id)| id.clone())
        .collect();
    let sql = format!(
        "SELECT id::text, slug, title FROM notes WHERE user_id = $1::uuid AND {PERSONAL} AND id = ANY($2::uuid[])"
    );
    let labels: HashMap<String, (String, String)> =
        sqlx::query_as::<_, (String, String, String)>(sqlx::AssertSqlSafe(sql))
            .bind(&user.id)
            .bind(&note_ids)
            .fetch_all(db)
            .await?
            .into_iter()
            .map(|(id, slug, title)| (id, (slug, title)))
            .collect();
    let mut node_of: HashMap<String, String> = HashMap::new();
    let mut nodes = Vec::with_capacity(refs.len());
    // ponytail: f64 for the ring geometry; at most 201 refs, exact as f64.
    #[allow(clippy::cast_precision_loss)]
    let spokes = (refs.len().saturating_sub(1)).max(1) as f64;
    for (i, (t, id)) in refs.iter().enumerate() {
        let key = format!("{t}:{id}");
        let node_id = format!("n{i}");
        node_of.insert(key.clone(), node_id.clone());
        let (x, y) = if i == 0 {
            (0, 0)
        } else {
            #[allow(clippy::cast_precision_loss)]
            let angle = 2.0 * std::f64::consts::PI * (i - 1) as f64 / spokes;
            (js_round(RING * angle.cos()), js_round(RING * angle.sin()))
        };
        let mut node = Map::new();
        node.insert("id".into(), json!(node_id));
        let slug = (t == "note").then(|| labels.get(id)).flatten();
        node.insert(
            "type".into(),
            json!(if slug.is_some() { "file" } else { "text" }),
        );
        node.insert("x".into(), json!(x));
        node.insert("y".into(), json!(y));
        node.insert("width".into(), json!(NODE_W));
        node.insert("height".into(), json!(NODE_H));
        match slug {
            Some((slug, _)) => node.insert("file".into(), json!(format!("{slug}.md"))),
            None => node.insert("text".into(), json!(key)),
        };
        if i == 0 {
            node.insert("color".into(), json!("5"));
        }
        node.insert("octipus:entityRef".into(), json!({ "type": t, "id": id }));
        nodes.push(Value::Object(node));
    }
    let mut out_edges = Vec::new();
    for e in &edges {
        let from = node_of.get(&format!("{}:{}", e.from_type, e.from_id));
        let to = match (&e.to_type, &e.to_id) {
            (Some(t), Some(id)) => node_of.get(&format!("{t}:{id}")),
            _ => None,
        };
        let (Some(from), Some(to)) = (from, to) else {
            continue;
        };
        let mut edge = Map::new();
        edge.insert("id".into(), json!(format!("e{}", out_edges.len())));
        edge.insert("fromNode".into(), json!(from));
        edge.insert("toNode".into(), json!(to));
        edge.insert("toEnd".into(), json!("arrow"));
        if e.link_type != "references" {
            edge.insert("label".into(), json!(e.link_type));
        }
        out_edges.push(Value::Object(edge));
    }
    Ok(Reply::ok(json!({ "nodes": nodes, "edges": out_edges })))
}

/// `Math.round(v)` as an integer (halves round up; `-0` prints as `0`).
fn js_round(v: f64) -> i64 {
    // ponytail: |v| <= 360, exact in i64.
    #[allow(clippy::cast_possible_truncation)]
    let r = (v + 0.5).floor() as i64;
    r
}

#[cfg(test)]
mod tests {
    use super::{hops, js_round, to_node};

    #[test]
    fn hands_over_repeated_keys_and_non_uuid_ids() {
        assert!(!to_node(None));
        assert!(!to_node(Some(
            "entryType=note&entryId=6e6e6e6e-6e6e-4e6e-8e6e-6e6e6e6e6e6e"
        )));
        assert!(to_node(Some("entryType=note&entryId=x")));
        assert!(to_node(Some("hops=1&hops=2")));
        assert!(to_node(Some("entryId=")));
    }

    #[test]
    fn hops_clamp_like_node() {
        assert_eq!(hops(None, 2.0), 2);
        assert_eq!(hops(None, 1.0), 1);
        assert_eq!(hops(Some(&"x".into()), 2.0), 2);
        assert_eq!(hops(Some(&"9".into()), 2.0), 5);
        assert_eq!(hops(Some(&"0".into()), 1.0), 1);
        assert_eq!(hops(Some(&"3abc".into()), 1.0), 3);
    }

    #[test]
    fn rounds_like_math_round() {
        assert_eq!(js_round(-0.4), 0);
        assert_eq!(js_round(-0.5), 0);
        assert_eq!(js_round(2.5), 3);
        assert_eq!(js_round(-359.999), -360);
    }
}
