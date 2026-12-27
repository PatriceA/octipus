//! Whose `embeddings` rows a search may read (src/core/rag/knowledge-scope.ts
//! `scopePredicate(scope, 'read')`, unaliased columns as the searches use it).

use std::fmt::Write as _;

use sqlx::{Postgres, QueryBuilder};

/// `metadata.source` of the product documentation corpus, readable everywhere.
pub const PRODUCT_DOCS_SOURCE: &str = "octipus-docs";

/// Node's `KnowledgeScope`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KnowledgeScope {
    /// The user's own rows of this workspace or user-level ones, never a space's.
    Personal {
        user_id: String,
        workspace_id: Option<String>,
    },
    /// A space's rows; a guest sees only the chunks of their folders.
    Space {
        workspace_id: String,
        guest: Option<GuestKnowledge>,
    },
    /// Every row (admin).
    Install,
}

/// Node's `GuestKnowledge`: the guest's folders and where indexed space files live.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuestKnowledge {
    pub folders: Vec<String>,
    /// `<workspace.rootPath>/spaces/<id>/files`.
    pub files_root: String,
}

/// `notInSpaceSql()`: a user-level row or one of a personal workspace.
pub(crate) const NOT_IN_SPACE: &str = "(workspace_id IS NULL OR EXISTS (SELECT 1 FROM workspaces pw WHERE pw.id = workspace_id AND pw.kind = 'personal'))";

/// Which rows a personal turn or request in the workspace `ws` (a bind such
/// as `$2`) reaches, by their workspace `column`: those of that workspace and
/// those that apply to everything, never another workspace's or a space's.
/// Without a workspace (`ws` is null) every personal workspace is reached.
/// The owner check is the caller's.
#[must_use]
pub fn workspace_rule(column: &str, ws: &str) -> String {
    format!(
        "({ws}::uuid IS NULL OR {column} = {ws}::uuid OR {column} IS NULL)
    AND ({column} IS NULL OR EXISTS (SELECT 1 FROM workspaces pw WHERE pw.id = {column} AND pw.kind = 'personal'))"
    )
}

/// The entities a `knowledge_links` row can join that belong to a workspace:
/// the link's type name, the table and its owner column. A profile belongs to
/// the user alone, a tag has no row.
pub const LINKED_ENTITIES: [(&str, &str, &str); 4] = [
    ("note", "notes", "user_id"),
    ("document", "documents", "user_id"),
    ("memory", "memories", "user_id"),
    ("artifact", "artifacts", "created_by_user_id"),
];

/// The links of `user` that a personal turn or request in `ws` reaches: the
/// [`workspace_rule`] on the link itself, and neither end may belong to
/// another workspace. `links` is the table's name or alias in the query.
#[must_use]
pub fn link_rule(links: &str, user: &str, ws: &str) -> String {
    let mut sql = format!(
        "{links}.user_id = {user}::uuid AND {}",
        workspace_rule(&format!("{links}.workspace_id"), ws)
    );
    for (kind, table, _) in LINKED_ENTITIES {
        let _ = write!(
            sql,
            "
    AND ({ws}::uuid IS NULL OR NOT EXISTS (SELECT 1 FROM {table} le WHERE le.workspace_id <> {ws}::uuid
      AND le.id IN (CASE WHEN {links}.from_type = '{kind}' THEN {links}.from_id END, CASE WHEN {links}.to_type = '{kind}' THEN {links}.to_id END)))"
        );
    }
    sql
}

/// `productDocsSql()`.
pub(crate) fn push_product_docs(qb: &mut QueryBuilder<Postgres>) {
    qb.push("(user_id IS NULL AND metadata->>'source' = ")
        .push_bind(PRODUCT_DOCS_SOURCE)
        .push(")");
}

/// `scopePredicate(scope, 'read')`, one parenthesised boolean expression.
pub(crate) fn push_read_predicate(qb: &mut QueryBuilder<Postgres>, scope: &KnowledgeScope) {
    push_scope_predicate(qb, scope, true);
}

/// `scopePredicate(scope, read ? 'read' : 'write')` over unaliased
/// `embeddings` columns: writing never reaches the product docs.
pub fn push_scope_predicate(qb: &mut QueryBuilder<Postgres>, scope: &KnowledgeScope, read: bool) {
    match scope {
        KnowledgeScope::Install => {
            qb.push("TRUE");
        }
        KnowledgeScope::Personal {
            user_id,
            workspace_id,
        } => {
            qb.push("((user_id = ")
                .push_bind(user_id.clone())
                .push("::uuid");
            if let Some(ws) = workspace_id {
                qb.push(" AND (workspace_id = ")
                    .push_bind(ws.clone())
                    .push("::uuid OR workspace_id IS NULL)");
            }
            qb.push(" AND ").push(NOT_IN_SPACE).push(")");
            if read {
                qb.push(" OR ");
                push_product_docs(qb);
            }
            qb.push(")");
        }
        KnowledgeScope::Space {
            workspace_id,
            guest,
        } => {
            qb.push("((workspace_id = ")
                .push_bind(workspace_id.clone())
                .push("::uuid");
            if let Some(guest) = guest {
                qb.push(" AND ");
                push_guest_rows(qb, workspace_id, guest);
            }
            qb.push(")");
            if read {
                qb.push(" OR ");
                push_product_docs(qb);
            }
            qb.push(")");
        }
    }
}

/// `guestRowsSql`: the chunks of notes in the guest's folders and of files under them.
fn push_guest_rows(qb: &mut QueryBuilder<Postgres>, workspace_id: &str, guest: &GuestKnowledge) {
    let mut note_folders: Vec<String> = Vec::new();
    for f in guest.folders.iter().map(|f| slugify(f)) {
        if !f.is_empty() && !note_folders.contains(&f) {
            note_folders.push(f);
        }
    }
    if note_folders.is_empty() && guest.folders.is_empty() {
        qb.push("FALSE");
        return;
    }
    qb.push("(");
    let mut first = true;
    if !note_folders.is_empty() {
        qb.push(
            "source_id IN (SELECT 'note:' || gn.id::text FROM notes gn WHERE gn.workspace_id = ",
        )
        .push_bind(workspace_id.to_owned())
        .push("::uuid AND (");
        for (i, f) in note_folders.iter().enumerate() {
            if i > 0 {
                qb.push(" OR ");
            }
            qb.push("(gn.slug = ")
                .push_bind(f.clone())
                .push(" OR starts_with(gn.slug, ")
                .push_bind(format!("{f}/"))
                .push("))");
        }
        qb.push("))");
        first = false;
    }
    for folder in &guest.folders {
        if !first {
            qb.push(" OR ");
        }
        first = false;
        qb.push("starts_with(source_id, ")
            .push_bind(format!("{}/", posix_join(&guest.files_root, folder)))
            .push(")");
    }
    qb.push(")");
}

/// JavaScript's `\s` and `trim`: Unicode `White_Space` plus U+FEFF minus
/// U+0085 (NEL); Rust's `char::is_whitespace` is plain `White_Space`.
pub(crate) fn is_js_whitespace(c: char) -> bool {
    (c.is_whitespace() && c != '\u{85}') || c == '\u{feff}'
}

/// `slugify` of src/core/knowledge/wikilink.ts: trimmed, lower-cased,
/// whitespace runs to `-`, everything but `[a-z0-9/_-]` dropped, `-` and `/`
/// runs collapsed, leading/trailing `-` and `/` stripped.
#[must_use]
pub fn slugify(input: &str) -> String {
    let ws = is_js_whitespace;
    let mut dashed = String::new();
    let mut in_ws = false;
    for c in input.trim_matches(ws).to_lowercase().chars() {
        if ws(c) {
            if !in_ws {
                dashed.push('-');
            }
            in_ws = true;
            continue;
        }
        in_ws = false;
        if c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '/' | '_' | '-') {
            dashed.push(c);
        }
    }
    let mut out = String::with_capacity(dashed.len());
    for c in dashed.chars() {
        if matches!(c, '-' | '/') && out.ends_with(c) {
            continue;
        }
        out.push(c);
    }
    out.trim_matches(|c| matches!(c, '-' | '/')).to_owned()
}

/// Node's `path.join` on POSIX: the parts joined by `/`, then normalised
/// (`.` dropped, `..` resolved, `/` runs collapsed, a trailing `/` kept).
#[must_use]
pub fn posix_join(a: &str, b: &str) -> String {
    let joined = match (a.is_empty(), b.is_empty()) {
        (true, true) => return ".".into(),
        (true, false) => b.to_owned(),
        (false, true) => a.to_owned(),
        (false, false) => format!("{a}/{b}"),
    };
    let absolute = joined.starts_with('/');
    let trailing = joined.ends_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for seg in joined.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                if parts.last().is_some_and(|p| *p != "..") {
                    parts.pop();
                } else if !absolute {
                    parts.push("..");
                }
            }
            s => parts.push(s),
        }
    }
    let mut out = parts.join("/");
    if absolute {
        out.insert(0, '/');
    }
    if out.is_empty() {
        out.push('.');
    }
    if trailing && !out.ends_with('/') {
        out.push('/');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugify_matches_the_wikilink_vectors() {
        // src/core/knowledge/wikilink.test.ts
        assert_eq!(slugify("My Great Note"), "my-great-note");
        assert_eq!(slugify("daily/2026-06-09"), "daily/2026-06-09");
        assert_eq!(slugify("Hello, World!"), "hello-world");
        assert_eq!(slugify("  --Foo   Bar-- "), "foo-bar");
        assert_eq!(slugify("a//b"), "a/b");
        let once = slugify("Some Weird / Title!!");
        assert_eq!(slugify(&once), once);
        assert_eq!(slugify("Café\u{feff} x"), "caf-x");
        assert_eq!(slugify("a - b"), "a-b");
        // NEL is not JavaScript whitespace: dropped, not dashed.
        assert_eq!(slugify("a\u{85}b"), "ab");
        assert_eq!(slugify("\u{85}a\u{85}"), "a");
    }

    #[test]
    fn posix_join_normalises_like_node() {
        assert_eq!(posix_join("/w/files", "team"), "/w/files/team");
        assert_eq!(posix_join("/w/files", "a/../b"), "/w/files/b");
        assert_eq!(posix_join("/w/files", "../../.."), "/");
        assert_eq!(posix_join("/w/files/", "./x//y/"), "/w/files/x/y/");
        assert_eq!(posix_join("rel", "../.."), "..");
        assert_eq!(posix_join("", ""), ".");
    }

    fn sql(scope: &KnowledgeScope) -> String {
        let mut qb = QueryBuilder::<Postgres>::new("");
        push_read_predicate(&mut qb, scope);
        qb.sql().as_str().to_owned()
    }

    #[test]
    fn predicates_have_node_shape() {
        assert_eq!(sql(&KnowledgeScope::Install), "TRUE");
        let personal = sql(&KnowledgeScope::Personal {
            user_id: "u".into(),
            workspace_id: None,
        });
        assert!(personal.starts_with("((user_id = $1::uuid AND (workspace_id IS NULL OR"));
        assert!(personal.ends_with("OR (user_id IS NULL AND metadata->>'source' = $2))"));
        let guest = sql(&KnowledgeScope::Space {
            workspace_id: "w".into(),
            guest: Some(GuestKnowledge {
                folders: vec!["!!".into()],
                files_root: "/f".into(),
            }),
        });
        // `!!` slugs to nothing: no note clause, but its file prefix stays.
        assert!(
            guest.contains("AND (starts_with(source_id, $2))"),
            "{guest}"
        );
        let none = sql(&KnowledgeScope::Space {
            workspace_id: "w".into(),
            guest: Some(GuestKnowledge {
                folders: vec![],
                files_root: "/f".into(),
            }),
        });
        assert!(none.contains("AND FALSE)"), "{none}");
    }
}
