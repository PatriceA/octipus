//! `GET /api/sessions/search?q&limit`: the caller's chats whose title or
//! messages contain every word of `q`.
//!
//! Words are found anywhere in the text and in any case, so a part of a
//! compound, a path or an identifier is found too; `"in quotes"` is one
//! phrase. The search reads the messages of the caller's own chats of the
//! current workspace, the ones `GET /api/sessions` lists.

use std::sync::Arc;

use axum::Extension;
use axum::extract::{RawQuery, State};
use octipus_models::js;
use serde_json::{Value, json};
use sqlx::AssertSqlSafe;

use super::{SCOPED, VISIBLE, binds, count_param, parse_row, session_json, user_of};
use crate::AppState;
use crate::pipeline::{Failure, Principal, Reply};
use crate::routes::notifications::query_map;
use crate::routes::spaces::done;

/// Characters of a query, and words read from it.
const MAX_QUERY: usize = 200;
const MAX_WORDS: usize = 10;
/// Chats in one answer.
const MAX_CHATS: i64 = 50;
/// Messages shown of one chat, the newest; `count` says how many there are.
const PER_CHAT: i64 = 3;
/// Characters of a snippet before its first match, and in all.
const BEFORE: usize = 40;
const SNIPPET: usize = 180;

/// The words and `"quoted phrases"` of a query.
fn terms(q: &str) -> Vec<String> {
    let mut terms: Vec<String> = Vec::new();
    // Every second part is inside quotes; one left open runs to the end.
    for (i, part) in q.split('"').enumerate() {
        if i % 2 == 1 {
            terms.push(part.trim().to_owned());
        } else {
            terms.extend(part.split_whitespace().map(str::to_owned));
        }
    }
    terms.retain(|t| !t.is_empty());
    terms.truncate(MAX_WORDS);
    terms
}

/// `term` anywhere, its `LIKE` wildcards taken literally.
fn pattern(term: &str) -> String {
    let mut p = String::from("%");
    for c in term.chars() {
        if matches!(c, '%' | '_' | '\\') {
            p.push('\\');
        }
        p.push(c);
    }
    p.push('%');
    p
}

/// One character in lower case, so that positions stay the text's own.
fn lower(c: char) -> char {
    let mut l = c.to_lowercase();
    match (l.next(), l.next()) {
        (Some(one), None) => one,
        _ => c,
    }
}

/// The text around the first match, on one line, as `[{ text, match }]`.
fn snippet(content: &str, terms: &[String]) -> Value {
    let text: Vec<char> = content
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .collect();
    let folded: Vec<char> = text.iter().copied().map(lower).collect();
    let words: Vec<Vec<char>> = terms
        .iter()
        .map(|t| {
            let one_line = t.split_whitespace().collect::<Vec<_>>().join(" ");
            one_line.chars().map(lower).collect()
        })
        .collect();
    let at = |i: usize| {
        words
            .iter()
            .filter(|w| folded[i..].starts_with(w))
            .map(Vec::len)
            .max()
    };
    let first = (0..folded.len()).find(|&i| at(i).is_some()).unwrap_or(0);
    let start = if first <= BEFORE { 0 } else { first - BEFORE };
    let end = (start + SNIPPET).min(text.len());

    let mut parts: Vec<(String, bool)> = Vec::new();
    let mut add = |chars: &[char], hit: bool| match parts.last_mut() {
        Some((last, was)) if *was == hit => last.extend(chars),
        _ => parts.push((chars.iter().collect(), hit)),
    };
    if start > 0 {
        add(&['…'], false);
    }
    let mut i = start;
    while i < end {
        let to = at(i).map_or(i + 1, |n| (i + n).min(end));
        add(&text[i..to], at(i).is_some());
        i = to;
    }
    if end < text.len() {
        add(&['…'], false);
    }
    parts
        .into_iter()
        .map(|(text, hit)| json!({ "text": text, "match": hit }))
        .collect()
}

/// `GET /api/sessions/search`.
pub(crate) async fn search(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    RawQuery(raw): RawQuery,
) -> Result<Reply, Failure> {
    let q = query_map(raw.as_deref());
    let query = q
        .get("q")
        .map(|t| js::trim(t))
        .filter(|t| js::utf16_len(t) <= MAX_QUERY)
        // Postgres takes no NUL in a text.
        .filter(|t| !t.contains('\0'))
        .ok_or_else(|| Failure::Validation("query".into()))?;
    let limit = count_param(&q, "limit", 20)?.clamp(1, MAX_CHATS);
    done(
        async {
            user_of(&p)?;
            let terms = terms(query);
            // One letter is in nearly every message.
            if terms.iter().all(|t| js::utf16_len(t) < 2) {
                return Ok(Reply::ok(json!({ "results": [], "hasMore": false })));
            }
            let db = state.db()?;
            let (owner, ws, space) = binds(&p, false);
            let patterns: Vec<String> = terms.iter().map(|t| pattern(t)).collect();
            // `$1` holds the place `SCOPED`'s callers use for an id.
            let rows: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!(
                "WITH hits AS MATERIALIZED (
                   SELECT m.id, m.session_id, m.created_at,
                          count(*) OVER (PARTITION BY m.session_id) AS n,
                          row_number() OVER (PARTITION BY m.session_id ORDER BY m.created_at DESC, m.id DESC) AS r
                   FROM messages m JOIN sessions s ON s.id = m.session_id
                   WHERE $1::text IS NULL AND {SCOPED} AND {VISIBLE} AND m.role IN ('user', 'assistant')
                     AND m.content ILIKE ALL($5::text[])
                 ), found AS (
                   SELECT s.id, h.n, coalesce(h.created_at, s.updated_at) AS at
                   FROM sessions s LEFT JOIN hits h ON h.session_id = s.id AND h.r = 1
                   WHERE {SCOPED} AND (h.id IS NOT NULL OR s.title ILIKE ALL($5::text[]))
                   ORDER BY at DESC, s.id LIMIT $6
                 )
                 SELECT json_build_object('session', ({})::json, 'count', coalesce(f.n, 0), 'messages', (
                   SELECT coalesce(json_agg(json_build_object('id', m.id, 'role', m.role, 'content', m.content,
                       'createdAt', {}) ORDER BY h.r), '[]'::json)
                   FROM hits h JOIN messages m ON m.id = h.id WHERE h.session_id = f.id AND h.r <= $7))::text
                 FROM found f JOIN sessions s ON s.id = f.id ORDER BY f.at DESC, f.id",
                session_json("s"),
                crate::routes::spaces::iso("m.created_at"),
            )))
            .bind(None::<String>)
            .bind(owner)
            .bind(ws)
            .bind(space)
            .bind(patterns)
            .bind(limit + 1)
            .bind(PER_CHAT)
            .fetch_all(db)
            .await?;
            let has_more = rows.len() as i64 > limit;
            let results = rows
                .iter()
                .take(rows.len() - usize::from(has_more))
                .map(|r| {
                    let row = parse_row(r)?;
                    let s = &row["session"];
                    let messages: Vec<Value> = row["messages"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .map(|m| {
                            json!({
                                "id": m["id"], "role": m["role"], "createdAt": m["createdAt"],
                                "snippet": snippet(m["content"].as_str().unwrap_or_default(), &terms),
                            })
                        })
                        .collect();
                    Ok(json!({
                        "session": { "id": s["id"], "title": s["title"], "updatedAt": s["updatedAt"] },
                        "count": row["count"],
                        "messages": messages,
                    }))
                })
                .collect::<Result<Vec<Value>, Failure>>()?;
            Ok(Reply::ok(json!({ "results": results, "hasMore": has_more })))
        }
        .await,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cut(content: &str, q: &str) -> String {
        let parts = snippet(content, &terms(q));
        parts
            .as_array()
            .unwrap()
            .iter()
            .map(|p| {
                let text = p["text"].as_str().unwrap();
                if p["match"] == true {
                    format!("[{text}]")
                } else {
                    text.to_owned()
                }
            })
            .collect()
    }

    #[test]
    fn a_query_is_words_and_phrases() {
        assert_eq!(terms(r#" red  "blue car" x"#), ["red", "blue car", "x"]);
        assert_eq!(terms(r#""still open"#), ["still open"]);
        assert!(terms(r#" "" " " "#).is_empty());
        assert_eq!(pattern(r"50%_\"), r"%50\%\_\\%");
    }

    #[test]
    fn a_snippet_shows_the_match_in_its_line() {
        assert_eq!(
            cut("Über\n\n  den Wolken", "über WOLK"),
            "[Über] den [Wolk]en"
        );
        assert_eq!(cut("a blue\ncar", "\"Blue car\""), "a [blue car]");
        // A character that has two in lower case moves nothing.
        assert_eq!(cut("İİİ match", "match"), "İİİ [match]");
        let long = format!("{} needle {}", "x".repeat(300), "y".repeat(300));
        let cut = cut(&long, "needle");
        assert!(cut.starts_with("…x") && cut.ends_with("y…"), "{cut}");
        assert_eq!(cut.chars().count(), SNIPPET + 4);
        assert!(cut.contains(" [needle] "));
        assert_eq!(snippet("", &terms("needle")), json!([]));
    }
}
