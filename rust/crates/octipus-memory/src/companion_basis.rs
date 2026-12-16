//! "Because you said…" (src/core/companion/basis.ts): a Companion write names
//! the owner's words that ask for it, and the server checks those words are
//! really there. A record of where authority came from, checked by code; it
//! does not judge whether the action fits the words.
//!
//! `normalize_basis_quote` is Node's `normalizeQuote`, not memory's
//! `normalize_quote_text` (which also folds `ß` and drops invisible characters).

use std::sync::LazyLock;

use regress::Regex;
use serde::Serialize;
use serde_json::Value;
use sqlx::PgPool;
use unicode_normalization::UnicodeNormalization;

use crate::text::{is_js_space, js_len, js_trim};

#[allow(clippy::expect_used)] // fixed patterns, checked by the tests
fn re(pattern: &str) -> Regex {
    Regex::with_flags(pattern, "u").expect("companion-basis pattern")
}

static MARKS: LazyLock<Regex> = LazyLock::new(|| re(r"\p{M}+"));
static LETTER_OR_NUMBER: LazyLock<Regex> = LazyLock::new(|| re(r"[\p{L}\p{N}]"));

/// `normalizeQuote`: NFKC, NFD, marks removed, lower case, typographic quotes
/// and dashes made plain, whitespace runs collapsed, trimmed.
#[must_use]
pub fn normalize_basis_quote(text: &str) -> String {
    let decomposed: String = text.nfkc().nfd().collect();
    let mut unmarked = String::with_capacity(decomposed.len());
    let mut last = 0;
    for m in MARKS.find_iter(&decomposed) {
        unmarked.push_str(&decomposed[last..m.range().start]);
        last = m.range().end;
    }
    unmarked.push_str(&decomposed[last..]);
    let mut out = String::with_capacity(unmarked.len());
    let mut in_space = false;
    for c in unmarked.to_lowercase().chars() {
        if is_js_space(c) {
            if !in_space {
                out.push(' ');
            }
            in_space = true;
            continue;
        }
        in_space = false;
        out.push(match c {
            '\u{2018}' | '\u{2019}' | '\u{201a}' | '\u{201b}' | '\u{2032}' | '`' | '\u{b4}' => '\'',
            '\u{201c}' | '\u{201d}' | '\u{201e}' | '\u{201f}' | '\u{2033}' | '\u{ab}'
            | '\u{bb}' => '"',
            '\u{2010}'..='\u{2015}' | '\u{2212}' => '-',
            c => c,
        });
    }
    js_trim(&out).to_owned()
}

/// `words`: space-separated tokens holding a letter or a number.
fn words(text: &str) -> usize {
    normalize_basis_quote(text)
        .split(' ')
        .filter(|w| LETTER_OR_NUMBER.find(w).is_some())
        .count()
}

/// `quoteFound`: the quote, without surrounding quote marks, is at least four
/// UTF-16 units and two words, and one source contains it after normalising.
#[must_use]
pub fn quote_found(quote: &str, sources: &[&str]) -> bool {
    let normal = normalize_basis_quote(quote);
    let needle = js_trim(normal.trim_matches(|c| c == '"' || c == '\''));
    if js_len(needle) < 4 || words(needle) < 2 {
        return false;
    }
    sources
        .iter()
        .any(|s| normalize_basis_quote(s).contains(needle))
}

/// `CompanionBasisRecord`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BasisRecord {
    pub source: &'static str,
    pub quote: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
    pub at: String,
}

/// One `CompanionOwnerInput` saved with a goal (only what the check reads).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnerInput {
    pub text: String,
    pub message_id: Option<String>,
}

/// Why a basis was not accepted.
#[derive(Debug, thiserror::Error)]
pub enum BasisError {
    /// `CompanionBasisError`: a definite no-op, with Node's message.
    #[error("{0}")]
    Refused(&'static str),
    #[error(transparent)]
    Db(#[from] sqlx::Error),
}

const GIVE_BASIS: &str = "Give a basis: {source:\"owner_message\"|\"goal\", quote:\"<the owner's exact words asking for this>\"}.";

/// `companionBasisSchema.safeParse`: a strict object, `source` one of the two
/// names, `quote` a string of 4–400 UTF-16 units after trimming.
fn parse_basis(raw: &Value) -> Option<(&'static str, String)> {
    let obj = raw.as_object()?;
    if obj.keys().any(|k| k != "source" && k != "quote") {
        return None;
    }
    let source = match obj.get("source")?.as_str()? {
        "owner_message" => "owner_message",
        "goal" => "goal",
        _ => return None,
    };
    let quote = js_trim(obj.get("quote")?.as_str()?);
    (4..=400)
        .contains(&js_len(quote))
        .then(|| (source, quote.to_owned()))
}

/// `ownerMessages`: the owner's own visible messages in the session's current
/// conversation, newest first. `since_24h` limits them to the last day (by
/// the database clock, where Node uses its own).
async fn owner_messages(
    db: &PgPool,
    session_id: &str,
    user_id: &str,
    limit: i64,
    since_24h: bool,
) -> Result<Vec<(String, String)>, sqlx::Error> {
    sqlx::query_as(
        "SELECT m.id::text, m.content FROM messages m JOIN sessions s ON s.id = m.session_id
         WHERE s.id = $1::uuid AND s.user_id = $2::uuid AND s.kind = 'chat'
           AND m.role = 'user'
           AND coalesce(m.metadata->>'visibility','visible') <> 'internal'
           AND (m.metadata->>'sessionGeneration' = coalesce(s.context->>'conversationGeneration', s.context->>'clearedAt', '')
             OR (m.metadata->>'sessionGeneration' IS NULL
               AND (coalesce(s.context->>'clearedAt', '') = '' OR m.created_at > (s.context->>'clearedAt')::timestamptz)))
           AND coalesce(m.metadata->>'trigger','user') = 'user'
           AND (NOT $4 OR m.created_at > now() - interval '24 hours')
         ORDER BY m.created_at DESC, m.id DESC LIMIT $3",
    )
    .bind(session_id)
    .bind(user_id)
    .bind(limit)
    .bind(since_24h)
    .fetch_all(db)
    .await
}

/// `verifyCompanionBasis`: check a basis the model supplied. `this_turn`
/// limits `owner_message` to the message that started the current owner
/// turn; `trigger` is the turn's (`user` for an owner turn).
///
/// # Errors
/// [`BasisError::Refused`] with Node's text, or a failed query.
pub async fn verify_companion_basis(
    db: &PgPool,
    raw: &Value,
    session_id: &str,
    user_id: &str,
    trigger: &str,
    goal: Option<&[OwnerInput]>,
    this_turn: bool,
) -> Result<BasisRecord, BasisError> {
    use BasisError::Refused;
    let (source, quote) = parse_basis(raw).ok_or(Refused(GIVE_BASIS))?;
    let at = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    if source == "owner_message" {
        if trigger != "user" {
            return Err(Refused(
                "Background work cannot cite a chat message; cite the owner's words saved with the goal (source \"goal\"), or ask the owner.",
            ));
        }
        let (limit, since) = if this_turn { (1, false) } else { (5, true) };
        let rows = owner_messages(db, session_id, user_id, limit, since).await?;
        let Some((id, _)) = rows
            .into_iter()
            .find(|(_, content)| quote_found(&quote, &[content]))
        else {
            return Err(Refused(if this_turn {
                "The quote is not in the owner's current message. This action needs the owner to ask for it now; ask them instead of acting."
            } else {
                "The quote is not in the owner's recent messages. Quote their exact words, or ask them."
            }));
        };
        return Ok(BasisRecord {
            source,
            quote,
            message_id: Some(id),
            at,
        });
    }
    if this_turn {
        return Err(Refused(
            "This action needs the owner's words from their current message (source \"owner_message\"); saved goal text is not enough.",
        ));
    }
    let goal = goal.ok_or(Refused("A goal basis needs an existing goal."))?;
    let input = goal
        .iter()
        .find(|i| quote_found(&quote, &[&i.text]))
        .ok_or(Refused(
            "The quote is not in the owner's words saved with this goal. Read the goal's ownerWords and quote them exactly, or ask the owner.",
        ))?;
    Ok(BasisRecord {
        source,
        quote,
        message_id: input.message_id.clone(),
        at,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn normalizes_like_node() {
        assert_eq!(
            normalize_basis_quote("  Deploy the “Solar” app — tonight\u{a0}\n please "),
            "deploy the \"solar\" app - tonight please"
        );
        assert_eq!(normalize_basis_quote("Déploie Ｓｏｌａｒ"), "deploie solar");
        // ß and zero-width spaces stay (unlike memory's normalisation).
        assert_eq!(normalize_basis_quote("Straße\u{200b}"), "straße\u{200b}");
    }

    #[test]
    fn quote_needs_two_words_and_a_match() {
        let src = ["Please message the Solar session to rerun the failing test"];
        assert!(quote_found("rerun the failing test", &src));
        assert!(quote_found("\"Rerun the failing test\"", &src));
        assert!(!quote_found("rerun", &src));
        assert!(!quote_found("ok !!", &["ok !! sure"]));
        assert!(!quote_found("rerun every test", &src));
    }

    #[test]
    fn basis_schema_is_strict() {
        let ok = parse_basis(&json!({ "source": "goal", "quote": "  ship it now " }));
        assert_eq!(ok, Some(("goal", "ship it now".to_owned())));
        assert!(parse_basis(&json!({ "source": "goal", "quote": "abc" })).is_none());
        assert!(parse_basis(&json!({ "source": "goal", "quote": "x".repeat(401) })).is_none());
        assert!(parse_basis(&json!({ "source": "memo", "quote": "ship it now" })).is_none());
        assert!(parse_basis(&json!({ "source": "goal", "quote": "ship it", "x": 1 })).is_none());
        assert!(parse_basis(&json!("ship it now")).is_none());
        assert!(parse_basis(&Value::Null).is_none());
    }

    #[test]
    fn basis_limits_use_trimmed_utf16_units() {
        for (quote, valid) in [
            ("\u{feff}a 😀\u{a0}".to_owned(), true),
            (" a b ".to_owned(), false),
            ("😀".repeat(200), true),
            (format!("{}a", "😀".repeat(200)), false),
        ] {
            assert_eq!(
                parse_basis(&json!({"source": "goal", "quote": quote})).is_some(),
                valid
            );
        }
        assert!(parse_basis(&json!({"source": "goal", "quote": 1234})).is_none());
        assert!(parse_basis(&json!({"quote": "ship it"})).is_none());
        assert!(quote_found("𐐀 b", &["𐐨 B"]));
        assert!(!quote_found("alpha beta", &["alpha", "beta"]));
    }

    #[tokio::test]
    async fn goal_basis_preserves_first_match_and_needs_no_database() {
        let db = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://localhost:1/unused")
            .unwrap();
        db.close().await;
        let inputs = [
            OwnerInput {
                text: "Déploy Ｓｏｌａｒ tonight".to_owned(),
                message_id: None,
            },
            OwnerInput {
                text: "Deploy Solar tomorrow".to_owned(),
                message_id: Some("second-message".to_owned()),
            },
        ];
        let basis = json!({"source": "goal", "quote": " Deploy Solar "});
        let record = verify_companion_basis(&db, &basis, "", "", "schedule", Some(&inputs), false)
            .await
            .unwrap();
        assert_eq!(record.quote, "Deploy Solar");
        assert_eq!(record.source, "goal");
        assert!(
            serde_json::to_value(record)
                .unwrap()
                .get("messageId")
                .is_none()
        );
        assert!(matches!(
            verify_companion_basis(&db, &basis, "", "", "user", Some(&inputs), true).await,
            Err(BasisError::Refused(reason)) if reason.contains("saved goal text is not enough")
        ));
        assert!(matches!(
            verify_companion_basis(&db, &basis, "", "", "schedule", None, false).await,
            Err(BasisError::Refused("A goal basis needs an existing goal."))
        ));
    }
}
