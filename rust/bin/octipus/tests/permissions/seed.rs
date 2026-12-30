//! One row in every table for one user, made from the database's own
//! description, so that a new table takes part without a word here.

use std::collections::{BTreeMap, HashMap, HashSet};

use sqlx::{AssertSqlSafe, PgPool, Row};

/// In every text the rows hold: no answer to somebody else may contain it.
pub const MARK: &str = "alice-private";

/// Rows made by hand, before the others.
const BY_HAND: &[&str] = &[
    "users",
    "workspaces",
    "workspace_members",
    "organizations",
    "org_members",
];

/// Tables without a user's data: settings and state of the install, and what
/// the seed of the install fills.
const INSTALL: &[&str] = &[
    "capabilities",
    "companion_admission_mutex",
    "companion_claim_mutex",
    "kv_queue",
    "kv_store",
    "plugin_marketplace_keys",
    "plugin_registry_state",
    "plugin_revocations",
    "retention_policies",
    "roles",
    "settings",
    "topics_config",
];

/// Values a rule in the code or in a check asks for: `table.column` or
/// `*.column`, then SQL. `{set}` is the set's name.
const VALUES: &[(&str, &str)] = &[
    ("agents.id", "gen_random_uuid()::text"),
    ("skills.id", "gen_random_uuid()::text"),
    ("swarm_nodes.id", "gen_random_uuid()::text"),
    ("artifact_data_sources.name", "'source'"),
    ("own:hooks.trigger", "'schedule'"),
    ("team:hooks.trigger", "'webhook'"),
    ("own:mail_messages.status", "'draft'"),
    ("artifacts.slug", "'{set}-slug'"),
    ("companion_goals.kind", "'thread'"),
    ("federation_instances.instance_id", "rpad('{set}', 26, 'a')"),
    ("monitors.interval_seconds", "60"),
    ("remote_spaces.host_instance_id", "rpad('{set}', 26, 'a')"),
    // A skill is for one workspace or shared with an organisation, never both.
    ("own:skills.org_id", "NULL"),
    ("team:skills.workspace_id", "NULL"),
    ("skill_selections.mode", "'always'"),
    ("skill_selections.workspace_id", "NULL"),
    ("team:sessions.kind", "'room'"),
    ("team:sessions.room_visibility", "'space'"),
];

/// Nullable texts that hold what a person wrote, so they get the mark too.
const CONTENT: &[&str] = &[
    "body",
    "content",
    "description",
    "excerpt",
    "instructions",
    "name",
    "notes",
    "prompt",
    "question",
    "reason",
    "result",
    "snippet",
    "subject",
    "summary",
    "text",
    "title",
];

struct Column {
    name: String,
    kind: String,
    nullable: bool,
    default: bool,
}

/// The first value that a check such as `status = ANY (ARRAY['a', 'b'])` allows.
fn allowed(check: &str, column: &str) -> Option<String> {
    let start = check.find(&format!("({column} = ANY (ARRAY["))?;
    let value = check[start..].split("ARRAY[").nth(1)?;
    value.starts_with('\'').then(|| {
        let value = value[1..].split('\'').next().unwrap_or_default();
        format!("'{value}'")
    })
}

/// The ids of the rows: per table, the primary key as text.
pub type Ids = BTreeMap<String, String>;

pub struct Owner<'a> {
    pub user: &'a str,
    pub workspace: &'a str,
    pub organization: &'a str,
    /// Tells the sets of rows apart where a text must be unique.
    pub set: &'a str,
}

/// # Panics
/// When a table takes no row: it needs an entry in `VALUES`.
#[allow(clippy::too_many_lines)] // one row, column by column
pub async fn one_of_everything(db: &PgPool, owner: &Owner<'_>) -> Ids {
    let mut columns: BTreeMap<String, Vec<Column>> = BTreeMap::new();
    for r in sqlx::query(
        "SELECT c.table_name::text, c.column_name::text, c.udt_name::text, c.is_nullable = 'YES',
                c.column_default IS NOT NULL OR c.is_generated = 'ALWAYS' OR c.is_identity = 'YES'
           FROM information_schema.columns c JOIN information_schema.tables t USING (table_schema, table_name)
          WHERE c.table_schema = 'public' AND t.table_type = 'BASE TABLE' ORDER BY c.ordinal_position",
    )
    .fetch_all(db)
    .await
    .unwrap()
    {
        columns.entry(r.get(0)).or_default().push(Column {
            name: r.get(1),
            kind: r.get(2),
            nullable: r.get(3),
            default: r.get(4),
        });
    }
    let pairs = async |sql: &str| -> Vec<(String, String, String)> {
        sqlx::query_as(AssertSqlSafe(sql.to_owned()))
            .fetch_all(db)
            .await
            .unwrap()
    };
    let refers: HashMap<(String, String), String> = pairs(
        "SELECT conrelid::regclass::text, a.attname::text, confrelid::regclass::text
           FROM pg_constraint JOIN pg_attribute a ON a.attrelid = conrelid AND a.attnum = conkey[1]
          WHERE contype = 'f'",
    )
    .await
    .into_iter()
    .map(|(t, c, to)| ((t, c), to))
    .collect();
    let checks = pairs(
        "SELECT conrelid::regclass::text, conname::text, pg_get_constraintdef(oid)
           FROM pg_constraint WHERE contype = 'c' AND conrelid <> 0",
    )
    .await;
    let keys: HashMap<String, String> = pairs(
        "SELECT conrelid::regclass::text, a.attname::text, ''
           FROM pg_constraint JOIN pg_attribute a ON a.attrelid = conrelid AND a.attnum = conkey[1]
          WHERE contype = 'p'",
    )
    .await
    .into_iter()
    .map(|(t, c, _)| (t, c))
    .collect();
    let labels: HashMap<String, String> = pairs(
        "SELECT DISTINCT ON (t.typname) t.typname::text, e.enumlabel::text, ''
           FROM pg_enum e JOIN pg_type t ON t.oid = e.enumtypid ORDER BY t.typname, e.enumsortorder",
    )
    .await
    .into_iter()
    .map(|(t, l, _)| (t, l))
    .collect();

    // The few keys that refer to another column than the primary key.
    let named_by: HashMap<(String, String), String> = pairs(
        "SELECT conrelid::regclass::text, a.attname::text, b.attname::text
           FROM pg_constraint c JOIN pg_attribute a ON a.attrelid = conrelid AND a.attnum = conkey[1]
           JOIN pg_attribute b ON b.attrelid = confrelid AND b.attnum = confkey[1]
          WHERE contype = 'f'",
    )
    .await
    .into_iter()
    .map(|(t, c, by)| ((t, c), by))
    .collect();

    let mut ids = Ids::new();
    for (table, id) in [
        ("users", owner.user),
        ("workspaces", owner.workspace),
        ("organizations", owner.organization),
    ] {
        ids.insert(table.into(), id.into());
    }
    let skip: HashSet<&str> = BY_HAND.iter().chain(INSTALL).copied().collect();
    let mut left: Vec<String> = columns
        .keys()
        .filter(|t| !skip.contains(t.as_str()))
        .cloned()
        .collect();
    // Parents first: a table waits until the rows it must refer to are there.
    let mut failed = Vec::new();
    while !left.is_empty() {
        let before = left.len();
        let mut later = Vec::new();
        for table in left {
            let waits = |c: &Column| {
                refers
                    .get(&(table.clone(), c.name.clone()))
                    .map(String::as_str)
                    .or_else(|| named(&c.name, &c.kind))
                    .is_some_and(|to| to != table && !ids.contains_key(to) && !skip.contains(to))
            };
            if columns[&table].iter().any(waits) {
                later.push(table);
                continue;
            }
            let (mut names, mut values) = (Vec::new(), Vec::new());
            for c in &columns[&table] {
                let set = |key: &str| {
                    VALUES
                        .iter()
                        .find(|(k, _)| *k == key)
                        .map(|(_, v)| v.replace("{set}", owner.set))
                };
                let to = refers.get(&(table.clone(), c.name.clone()));
                let value = if let Some(v) = set(&format!(
                    "{}:{table}.{}",
                    owner.set.trim_end_matches("tools"),
                    c.name
                ))
                .or_else(|| set(&format!("{table}.{}", c.name)))
                .or_else(|| set(&format!("*.{}", c.name)))
                {
                    v
                } else if let Some(to) = to {
                    match ids.get(to) {
                        Some(id) if *to != table => {
                            let by = &named_by[&(table.clone(), c.name.clone())];
                            match keys.get(to) {
                                Some(key) if key != by => format!(
                                    "(SELECT \"{by}\" FROM {to} WHERE \"{key}\"::text = '{id}')"
                                ),
                                _ => format!("'{id}'"),
                            }
                        }
                        _ if c.nullable => continue,
                        _ => "NULL".into(),
                    }
                } else if let Some(v) = named(&c.name, &c.kind)
                    .filter(|t| *t != table)
                    .and_then(|t| ids.get(t))
                {
                    format!("'{v}'")
                } else if let Some(v) = checks
                    .iter()
                    .filter(|(t, ..)| *t == table && !c.nullable)
                    .find_map(|(_, _, def)| allowed(def, &c.name))
                {
                    v
                } else if c.default {
                    continue;
                } else {
                    let mark = format!("{MARK} {} {table}.{}", owner.set, c.name);
                    let content = CONTENT.contains(&c.name.as_str());
                    match c.kind.as_str() {
                        "text" | "varchar" if !c.nullable || content => format!("'{mark}'"),
                        "jsonb" if !c.nullable || content => format!("'{{\"note\": \"{mark}\"}}'"),
                        _ if c.nullable => continue,
                        "uuid" => "gen_random_uuid()".into(),
                        "bool" => "false".into(),
                        "timestamptz" | "timestamp" | "date" => "now() + interval '1 day'".into(),
                        "_text" | "_uuid" => "'{}'".into(),
                        "inet" => "'127.0.0.1'".into(),
                        "vector" => "array_fill(0.1, ARRAY[1024])::vector".into(),
                        "bytea" => format!("'{mark}'::bytea"),
                        "int2" | "int4" | "int8" | "float4" | "float8" | "numeric" => "1".into(),
                        kind => labels
                            .get(kind)
                            .map_or_else(|| "NULL".into(), |l| format!("'{l}'")),
                    }
                };
                names.push(format!("\"{}\"", c.name));
                values.push(value);
            }
            let key = keys.get(&table).map_or("''", String::as_str);
            let sql = format!(
                "INSERT INTO {table} ({}) VALUES ({}) RETURNING {key}::text",
                names.join(", "),
                values.join(", ")
            );
            match sqlx::query_scalar::<_, String>(AssertSqlSafe(sql.clone()))
                .fetch_one(db)
                .await
            {
                Ok(id) => {
                    ids.insert(table, id);
                }
                // One per user or space, and the first set has it, with all below it.
                Err(sqlx::Error::Database(e))
                    if e.is_unique_violation() && owner.set != "own"
                        || e.is_foreign_key_violation() && owner.set.ends_with("tools") =>
                {
                    ids.insert(table, "00000000-0000-4000-8000-00000000dead".into());
                }
                Err(e) => {
                    failed.push(format!("{table}: {e}\n    {sql}"));
                    // Let the tables that refer to it go on.
                    ids.insert(table, "00000000-0000-4000-8000-00000000dead".into());
                }
            }
        }
        left = later;
        assert!(
            left.len() < before,
            "these tables refer to each other: {left:?}"
        );
    }
    let slug = sqlx::query_scalar("SELECT slug FROM artifacts WHERE id::text = $1")
        .bind(&ids["artifacts"])
        .fetch_one(db)
        .await;
    ids.insert("artifacts.slug".into(), slug.unwrap_or_default());
    ids.insert("artifact_data_sources.name".into(), "source".into());
    assert!(
        failed.is_empty(),
        "{} tables took no row:\n{}",
        failed.len(),
        failed.join("\n")
    );
    ids
}

/// The table of a column that names a row without a foreign key.
fn named(column: &str, kind: &str) -> Option<&'static str> {
    if !matches!(kind, "uuid" | "text" | "varchar") {
        return None;
    }
    Some(match column {
        "user_id" | "owner_id" | "created_by" | "author_id" | "owner_user_id" => "users",
        "session_id" | "root_session_id" => "sessions",
        "workspace_id" => "workspaces",
        "agent_id" | "root_agent_id" => "agents",
        "pipeline_id" => "pipelines",
        _ => return None,
    })
}
