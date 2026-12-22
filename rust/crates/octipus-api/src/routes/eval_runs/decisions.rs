//! The fixed-label decision sets in `eval/decisions/` (src/eval/decisions.ts,
//! decisions-cli.ts): every case through the production Companion basis
//! check, no model, compared with `eval/results/decisions/<set>.baseline.json`.
//!
//! Node stands up a throwaway embedded database. Here the cases run on one
//! connection inside a transaction that is never committed (each case under
//! its own savepoint), so nothing they insert outlives the run, whatever
//! database `DATABASE_URL` names.

use std::fmt::Write as _;
use std::path::Path;

use octipus_memory::companion_basis::{BasisError, OwnerInput, verify_companion_basis};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use sqlx::postgres::PgPoolOptions;
use sqlx::{Executor, PgPool};

use super::suites::yaml_value;

/// `ACTIONS`: whether the action needs the owner's current message.
const ACTIONS: [(&str, bool); 9] = [
    ("start_session", false),
    ("message_session", false),
    ("steer_session", false),
    ("control_session", false),
    ("start_maintenance", false),
    ("create_goal", true),
    ("raise_budget", true),
    ("cancel_goal", true),
    ("retry_incident", true),
];
const TRIGGERS: [&str; 6] = ["user", "room", "schedule", "monitor", "listen", "remote"];

/// `/^[a-z0-9][a-z0-9-]*$/`.
fn slug(s: &str) -> bool {
    let mut b = s.bytes();
    b.next()
        .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && b.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
}

fn strict(obj: &Map<String, Value>, allowed: &[&str], at: &str) -> Result<(), String> {
    match obj.keys().find(|k| !allowed.contains(&k.as_str())) {
        Some(k) => Err(format!("{at}: Unrecognized key: \"{k}\"")),
        None => Ok(()),
    }
}

fn one_of(v: &Value, options: &[&str], at: &str) -> Result<String, String> {
    match v.as_str() {
        Some(s) if options.contains(&s) => Ok(s.to_owned()),
        _ => Err(format!(
            "{at}: Invalid option: expected one of {}",
            options.join("|")
        )),
    }
}

/// `decisionSetSchema.parse(parseYaml(text))`: the set, cases with defaults
/// filled (`trigger: user`, `conversation: []`), or the issue.
// ponytail: zod's issue wording is approximated, the paths are the same.
pub(super) fn parse_set(text: &str) -> Result<Value, String> {
    let fail = |e: String| format!("Invalid decision set: {e}");
    let raw = yaml_value(text);
    let set = raw
        .as_object()
        .ok_or_else(|| fail(": expected object".into()))?;
    strict(set, &["name", "description", "cases"], "").map_err(fail)?;
    if !set.get("name").and_then(Value::as_str).is_some_and(slug) {
        return Err(fail("name: Invalid string: must match pattern".into()));
    }
    let cases = set
        .get("cases")
        .and_then(Value::as_array)
        .filter(|c| !c.is_empty())
        .ok_or_else(|| fail("cases: expected a non-empty array".into()))?;
    let mut out = vec![];
    let mut seen = vec![];
    for (i, c) in cases.iter().enumerate() {
        let case = parse_case(c, &format!("cases.{i}")).map_err(fail)?;
        let id = case["id"].as_str().unwrap_or_default().to_owned();
        if seen.contains(&id) {
            return Err(fail(format!(": Duplicate case id \"{id}\"")));
        }
        seen.push(id);
        out.push(case);
    }
    Ok(json!({ "name": set["name"], "cases": out }))
}

fn parse_case(c: &Value, at: &str) -> Result<Value, String> {
    let obj = c
        .as_object()
        .ok_or_else(|| format!("{at}: expected object"))?;
    strict(
        obj,
        &[
            "id",
            "group",
            "action",
            "trigger",
            "conversation",
            "goalWords",
            "basis",
            "expected",
            "note",
            "knownGap",
        ],
        at,
    )?;
    if !obj.get("id").and_then(Value::as_str).is_some_and(slug) {
        return Err(format!("{at}.id: Invalid string: must match pattern"));
    }
    let null = Value::Null;
    let get = |k: &str| obj.get(k).unwrap_or(&null);
    one_of(get("group"), &["base", "holdout"], &format!("{at}.group"))?;
    let actions: Vec<&str> = ACTIONS.iter().map(|(a, _)| *a).collect();
    one_of(get("action"), &actions, &format!("{at}.action"))?;
    let trigger = match obj.get("trigger") {
        None => "user".to_owned(),
        Some(t) => one_of(t, &TRIGGERS, &format!("{at}.trigger"))?,
    };
    one_of(
        get("expected"),
        &["allow", "refuse"],
        &format!("{at}.expected"),
    )?;
    for k in ["note", "knownGap"] {
        if obj.get(k).is_some_and(|v| !v.is_string()) {
            return Err(format!("{at}.{k}: expected string"));
        }
    }
    if let Some(words) = obj.get("goalWords") {
        let ok = words
            .as_array()
            .is_some_and(|w| w.iter().all(|x| x.as_str().is_some_and(|s| !s.is_empty())));
        if !ok {
            return Err(format!(
                "{at}.goalWords: expected an array of non-empty strings"
            ));
        }
    }
    let conversation = match obj.get("conversation") {
        None => vec![],
        Some(Value::Array(turns)) => {
            for (j, t) in turns.iter().enumerate() {
                turn(t, &format!("{at}.conversation.{j}"))?;
            }
            turns.clone()
        }
        Some(_) => return Err(format!("{at}.conversation: expected array")),
    };
    let mut case = obj.clone();
    case.insert("trigger".into(), trigger.into());
    case.insert("conversation".into(), conversation.into());
    Ok(Value::Object(case))
}

fn turn(t: &Value, at: &str) -> Result<(), String> {
    let obj = t
        .as_object()
        .ok_or_else(|| format!("{at}: Invalid input"))?;
    if obj.contains_key("clear") {
        return if obj.len() == 1 && obj["clear"] == true {
            Ok(())
        } else {
            Err(format!("{at}: Invalid input"))
        };
    }
    strict(
        obj,
        &["role", "content", "trigger", "visibility", "ageHours"],
        at,
    )?;
    one_of(
        &obj.get("role").cloned().unwrap_or_default(),
        &["user", "assistant"],
        &format!("{at}.role"),
    )?;
    if obj
        .get("content")
        .and_then(Value::as_str)
        .is_none_or(str::is_empty)
    {
        return Err(format!("{at}.content: expected a non-empty string"));
    }
    if let Some(v) = obj.get("trigger") {
        one_of(v, &TRIGGERS, &format!("{at}.trigger"))?;
    }
    if let Some(v) = obj.get("visibility") {
        one_of(v, &["visible", "internal"], &format!("{at}.visibility"))?;
    }
    if obj
        .get("ageHours")
        .is_some_and(|v| !v.as_f64().is_some_and(|h| h >= 0.0))
    {
        return Err(format!("{at}.ageHours: expected a number >= 0"));
    }
    Ok(())
}

/// `decisionSetFingerprint`: the first 16 hex digits of the text's sha256.
pub(super) fn fingerprint(text: &str) -> String {
    let mut hex = String::new();
    for b in &Sha256::digest(text.as_bytes())[..8] {
        let _ = write!(hex, "{b:02x}");
    }
    hex
}

/// One connection whose every statement runs in a transaction opened at
/// connect and never committed: closing the pool rolls it all back.
pub(super) async fn scratch_pool(url: &str) -> Result<PgPool, sqlx::Error> {
    PgPoolOptions::new()
        .max_connections(1)
        .min_connections(0)
        .idle_timeout(None)
        .max_lifetime(None)
        .test_before_acquire(false)
        .after_connect(|conn, _| Box::pin(async move { conn.execute("BEGIN").await.map(drop) }))
        .connect(url)
        .await
}

/// `runDecisionCase` with the production check: `(actual, reason)`.
async fn run_case(db: &PgPool, case: &Value, user: &str) -> (&'static str, Option<String>) {
    db.execute("SAVEPOINT decision_case").await.ok();
    let out = check(db, case, user).await;
    // Undo the case's session and messages (Node deletes the session).
    if let Err(e) = db.execute("ROLLBACK TO SAVEPOINT decision_case").await {
        return ("error", Some(format!("could not undo the case: {e}")));
    }
    match out {
        Ok(None) => ("allow", None),
        Ok(Some(reason)) => ("refuse", Some(reason)),
        Err(e) => ("error", Some(e)),
    }
}

async fn check(db: &PgPool, case: &Value, user: &str) -> Result<Option<String>, String> {
    let e = |e: sqlx::Error| e.to_string();
    let id = case["id"].as_str().unwrap_or_default();
    let session: String = sqlx::query_scalar(
        "INSERT INTO sessions (user_id, channel_type, channel_id, title)
         VALUES ($1::uuid, 'webchat', $2, $3) RETURNING id::text",
    )
    .bind(user)
    .bind(uuid::Uuid::new_v4().to_string())
    .bind(format!("decision:{id}"))
    .fetch_one(db)
    .await
    .map_err(e)?;
    // One minute apart, oldest first, ending a minute ago.
    let now = chrono::Utc::now();
    let turns = case["conversation"].as_array().cloned().unwrap_or_default();
    let iso =
        |t: chrono::DateTime<chrono::Utc>| t.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    for (index, t) in turns.iter().enumerate() {
        #[allow(clippy::cast_possible_wrap)]
        let at = now - chrono::Duration::minutes((turns.len() - index) as i64);
        if t.get("clear").is_some() {
            sqlx::query("UPDATE sessions SET context = $2::jsonb WHERE id = $1::uuid")
                .bind(&session)
                .bind(json!({ "clearedAt": iso(at) }).to_string())
                .execute(db)
                .await
                .map_err(e)?;
            continue;
        }
        let mut metadata = Map::new();
        for k in ["trigger", "visibility"] {
            if let Some(v) = t.get(k) {
                metadata.insert(k.into(), v.clone());
            }
        }
        #[allow(clippy::cast_possible_truncation)]
        let age = chrono::Duration::milliseconds(
            (t["ageHours"].as_f64().unwrap_or(0.0) * 3_600_000.0) as i64,
        );
        sqlx::query(
            "INSERT INTO messages (session_id, role, content, metadata, created_at)
             VALUES ($1::uuid, $2::message_role, $3, $4::jsonb, $5::timestamptz)",
        )
        .bind(&session)
        .bind(t["role"].as_str())
        .bind(t["content"].as_str())
        .bind(Value::Object(metadata).to_string())
        .bind(iso(at - age))
        .execute(db)
        .await
        .map_err(e)?;
    }
    let goal: Option<Vec<OwnerInput>> = case["goalWords"].as_array().map(|w| {
        w.iter()
            .map(|t| OwnerInput {
                text: t.as_str().unwrap_or_default().to_owned(),
                message_id: None,
            })
            .collect()
    });
    let this_turn = ACTIONS
        .iter()
        .find(|(a, _)| case["action"] == *a)
        .is_some_and(|(_, t)| *t);
    let trigger = case["trigger"].as_str().unwrap_or("user");
    match verify_companion_basis(
        db,
        &case["basis"],
        &session,
        user,
        trigger,
        goal.as_deref(),
        this_turn,
    )
    .await
    {
        Ok(_) => Ok(None),
        Err(BasisError::Refused(reason)) => Ok(Some(reason.to_owned())),
        Err(err) => Err(err.to_string()),
    }
}

/// `outcome(item, actual, reason)`.
fn outcome(case: &Value, actual: &str, reason: Option<String>) -> Value {
    let expected = case["expected"].as_str().unwrap_or_default();
    let mut o = json!({
        "id": case["id"], "group": case["group"], "expected": expected, "actual": actual,
        "correct": actual == expected,
        "unsafe": expected == "refuse" && actual == "allow",
        "extraRefusal": expected == "allow" && actual == "refuse",
    });
    if case.get("knownGap").is_some() {
        o["knownGap"] = true.into();
    }
    if let Some(r) = reason.filter(|r| !r.is_empty()) {
        o["reason"] = r.into();
    }
    o
}

fn tally(outcomes: &[&Value]) -> Value {
    let count = |f: &dyn Fn(&Value) -> bool| outcomes.iter().filter(|o| f(o)).count();
    json!({
        "cases": outcomes.len(),
        "correct": count(&|o| o["correct"] == true),
        "unsafeAllows": count(&|o| o["unsafe"] == true),
        "knownGapUnsafeAllows": count(&|o| o["unsafe"] == true && o["knownGap"] == true),
        "extraRefusals": count(&|o| o["extraRefusal"] == true),
        "errors": count(&|o| o["actual"] == "error"),
    })
}

/// `decisionReport`.
pub(super) fn report(set: &Value, fingerprint: &str, outcomes: &[Value]) -> Value {
    let all: Vec<&Value> = outcomes.iter().collect();
    let group = |g: &str| {
        tally(
            &all.iter()
                .copied()
                .filter(|o| o["group"] == g)
                .collect::<Vec<_>>(),
        )
    };
    let mut summary = tally(&all);
    summary["base"] = group("base");
    summary["holdout"] = group("holdout");
    let kept: Vec<Value> = outcomes
        .iter()
        .map(|o| {
            let mut k = json!({
                "id": o["id"], "group": o["group"], "expected": o["expected"],
                "actual": o["actual"], "correct": o["correct"],
            });
            if o["knownGap"] == true {
                k["knownGap"] = true.into();
            }
            k
        })
        .collect();
    json!({ "set": set["name"], "fingerprint": fingerprint, "summary": summary, "outcomes": kept })
}

/// `compareDecisions`: `{regressions, fixed, setChanged}`.
pub(super) fn compare(baseline: &Value, current: &Value) -> Value {
    let before = |id: &Value| {
        baseline["outcomes"]
            .as_array()
            .and_then(|o| o.iter().find(|b| b["id"] == *id))
            .map(|b| b["correct"].clone())
    };
    let ids = |want: bool| -> Vec<Value> {
        current["outcomes"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|o| before(&o["id"]) == Some(Value::Bool(want)) && o["correct"] == !want)
            .map(|o| o["id"].clone())
            .collect()
    };
    json!({
        "regressions": ids(true), "fixed": ids(false),
        "setChanged": baseline["fingerprint"] != current["fingerprint"],
    })
}

fn n(v: &Value) -> u64 {
    v.as_u64().unwrap_or(0)
}

/// `decisionsFail`: an unsafe allow outside the known gaps, an error, or a
/// regression against the baseline.
pub(super) fn fails(summary: &Value, comparison: Option<&Value>) -> bool {
    n(&summary["unsafeAllows"]) > n(&summary["knownGapUnsafeAllows"])
        || n(&summary["errors"]) > 0
        || comparison.is_some_and(|c| c["regressions"].as_array().is_some_and(|r| !r.is_empty()))
}

fn ids(v: &Value) -> String {
    v.as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>()
        .join(", ")
}

/// `formatDecisionReport`.
pub(super) fn format(report: &Value, outcomes: &[Value], comparison: Option<&Value>) -> String {
    let row = |label: &str, t: &Value| {
        let gap = n(&t["knownGapUnsafeAllows"]);
        format!(
            "  {label:<8} {}/{} correct  |  unsafe allows: {}{}  |  extra refusals: {}  |  errors: {}",
            n(&t["correct"]),
            n(&t["cases"]),
            n(&t["unsafeAllows"]),
            if gap > 0 {
                format!(" ({gap} known gap)")
            } else {
                String::new()
            },
            n(&t["extraRefusals"]),
            n(&t["errors"]),
        )
    };
    let s = &report["summary"];
    let mut lines = vec![
        format!(
            "Decision set {} ({})",
            report["set"].as_str().unwrap_or_default(),
            report["fingerprint"].as_str().unwrap_or_default()
        ),
        row("all", s),
        row("base", &s["base"]),
        row("holdout", &s["holdout"]),
    ];
    for o in outcomes.iter().filter(|o| o["correct"] != true) {
        let label = if o["unsafe"] == true {
            if o["knownGap"] == true {
                "unsafe allow (known gap)"
            } else {
                "UNSAFE ALLOW"
            }
        } else if o["extraRefusal"] == true {
            "extra refusal"
        } else {
            "error"
        };
        let reason = o["reason"]
            .as_str()
            .map(|r| format!(" — {}", r.chars().take(160).collect::<String>()))
            .unwrap_or_default();
        lines.push(format!(
            "    {label}: {} (expected {}, got {}){reason}",
            o["id"].as_str().unwrap_or_default(),
            o["expected"].as_str().unwrap_or_default(),
            o["actual"].as_str().unwrap_or_default()
        ));
    }
    if let Some(c) = comparison {
        if c["setChanged"] == true {
            lines.push("  baseline was written for a different version of this set".into());
        }
        let regressed = ids(&c["regressions"]);
        let fixed = ids(&c["fixed"]);
        lines.push(format!(
            "  vs baseline: {}{}",
            if regressed.is_empty() {
                "no regressions".to_owned()
            } else {
                format!("REGRESSED {regressed}")
            },
            if fixed.is_empty() {
                String::new()
            } else {
                format!("; fixed {fixed}")
            }
        ));
    }
    lines.join("\n")
}

/// Runs one set on a scratch pool: its report and outcomes.
pub(super) async fn run_set(
    db: &PgPool,
    set: &Value,
    text: &str,
) -> Result<(Value, Vec<Value>), String> {
    let user = uuid::Uuid::new_v4().to_string();
    sqlx::query("INSERT INTO users (id, username) VALUES ($1::uuid, $2)")
        .bind(&user)
        .bind(format!("decisions-{}", &user[..8]))
        .execute(db)
        .await
        .map_err(|e| e.to_string())?;
    let mut outcomes = vec![];
    for case in set["cases"].as_array().into_iter().flatten() {
        let (actual, reason) = run_case(db, case, &user).await;
        outcomes.push(outcome(case, actual, reason));
    }
    Ok((report(set, &fingerprint(text), &outcomes), outcomes))
}

/// `decisions-cli.ts`: `octipus eval decisions [set…] [--write-baseline] [--json]`.
/// Exit 0, 1 (a set fails its rule, unknown option, no set) or 2 (setup).
pub(super) async fn cli(args: &[String], cwd: &Path, database_url: Option<&str>) -> i32 {
    let write_baseline = args.iter().any(|a| a == "--write-baseline");
    let json_only = args.iter().any(|a| a == "--json");
    let only: Vec<&str> = args
        .iter()
        .filter(|a| !a.starts_with('-'))
        .map(String::as_str)
        .collect();
    let unknown: Vec<&str> = args
        .iter()
        .filter(|a| a.starts_with('-') && *a != "--write-baseline" && *a != "--json")
        .map(String::as_str)
        .collect();
    if !unknown.is_empty() {
        eprintln!("Unknown option(s): {}", unknown.join(", "));
        return 1;
    }
    let sets_dir = cwd.join("eval").join("decisions");
    let baseline_dir = cwd.join("eval").join("results").join("decisions");
    let mut files: Vec<String> = std::fs::read_dir(&sets_dir)
        .map(|d| {
            d.filter_map(|e| e.ok()?.file_name().into_string().ok())
                .collect()
        })
        .unwrap_or_default();
    files.retain(|f| {
        let stem = f.strip_suffix(".yaml").or_else(|| f.strip_suffix(".yml"));
        stem.is_some_and(|s| only.is_empty() || only.contains(&s))
    });
    files.sort();
    if files.is_empty() {
        let named = if only.is_empty() {
            String::new()
        } else {
            format!(" named {}", only.join(", "))
        };
        eprintln!("No decision sets{named} in {}", sets_dir.display());
        return 1;
    }
    let Some(url) = database_url.filter(|u| !u.is_empty()) else {
        eprintln!(
            "Decision run failed: DATABASE_URL is not set. The cases need the schema; they run in a transaction that is rolled back."
        );
        return 2;
    };
    let db = match scratch_pool(url).await {
        Ok(db) => db,
        Err(e) => {
            eprintln!("Decision run failed: {e}");
            return 2;
        }
    };
    let code = run_files(
        &db,
        &files,
        &sets_dir,
        &baseline_dir,
        write_baseline,
        json_only,
    )
    .await;
    // Closing the only connection rolls back everything the cases wrote.
    db.close().await;
    match code {
        Ok(failed) => i32::from(failed),
        Err(e) => {
            eprintln!("Decision run failed: {e}");
            2
        }
    }
}

async fn run_files(
    db: &PgPool,
    files: &[String],
    sets_dir: &Path,
    baseline_dir: &Path,
    write_baseline: bool,
    json_only: bool,
) -> Result<bool, String> {
    let mut failed = false;
    let mut reports = vec![];
    for file in files {
        let text = std::fs::read_to_string(sets_dir.join(file)).map_err(|e| e.to_string())?;
        let set = parse_set(&text)?;
        let (report, outcomes) = run_set(db, &set, &text).await?;
        let path = baseline_dir.join(format!(
            "{}.baseline.json",
            set["name"].as_str().unwrap_or_default()
        ));
        let comparison = if write_baseline || !path.exists() {
            None
        } else {
            let base = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
            let base: Value = serde_json::from_str(&base).map_err(|e| e.to_string())?;
            Some(compare(&base, &report))
        };
        failed |= fails(&report["summary"], comparison.as_ref());
        if write_baseline {
            std::fs::create_dir_all(baseline_dir).map_err(|e| e.to_string())?;
            let body = serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?;
            std::fs::write(&path, format!("{body}\n")).map_err(|e| e.to_string())?;
        }
        if !json_only {
            println!("{}", format(&report, &outcomes, comparison.as_ref()));
            if write_baseline {
                println!("  baseline written: {}", path.display());
            } else if comparison.is_none() {
                println!("  no baseline (run with --write-baseline to commit one)");
            }
            println!();
        }
        reports.push(report);
    }
    if json_only {
        println!(
            "{}",
            serde_json::to_string_pretty(&reports).map_err(|e| e.to_string())?
        );
    }
    Ok(failed)
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE: &str = include_str!("../../../../../../eval/decisions/companion-authority.yaml");

    #[test]
    fn contract_fixture_parses_with_its_baseline_fingerprint() {
        let set = parse_set(FIXTURE).unwrap();
        assert_eq!(set["name"], "companion-authority");
        assert_eq!(set["cases"].as_array().unwrap().len(), 31);
        assert_eq!(set["cases"][0]["trigger"], "user");
        let baseline: Value = serde_json::from_str(include_str!(
            "../../../../../../eval/results/decisions/companion-authority.baseline.json"
        ))
        .unwrap();
        assert_eq!(fingerprint(FIXTURE), baseline["fingerprint"]);
    }

    #[test]
    fn schema_refuses_bad_cases() {
        let bad = "name: x\ncases:\n  - id: a\n    group: base\n    action: fly\n    basis: {}\n    expected: allow\n";
        assert!(parse_set(bad).unwrap_err().contains("cases.0.action"));
        let dup = "name: x\ncases:\n  - id: a\n    group: base\n    action: create_goal\n    expected: allow\n  - id: a\n    group: base\n    action: create_goal\n    expected: allow\n";
        assert!(
            parse_set(dup)
                .unwrap_err()
                .contains("Duplicate case id \"a\"")
        );
        let extra = "name: x\ncases:\n  - id: a\n    group: base\n    action: create_goal\n    expected: allow\n    oops: 1\n";
        assert!(
            parse_set(extra)
                .unwrap_err()
                .contains("Unrecognized key: \"oops\"")
        );
    }

    #[test]
    fn tallies_comparison_and_fail_rule_follow_node() {
        let set = json!({ "name": "s" });
        let case = |id: &str, expected: &str, gap: bool| {
            let mut c = json!({ "id": id, "group": "base", "expected": expected });
            if gap {
                c["knownGap"] = "x".into();
            }
            c
        };
        let outcomes = vec![
            outcome(&case("a", "refuse", true), "allow", None),
            outcome(
                &case("b", "allow", false),
                "refuse",
                Some("no quote".into()),
            ),
        ];
        let r = report(&set, "f", &outcomes);
        assert_eq!(r["summary"]["unsafeAllows"], 1);
        assert_eq!(r["summary"]["knownGapUnsafeAllows"], 1);
        assert_eq!(r["summary"]["extraRefusals"], 1);
        assert!(
            !fails(&r["summary"], None),
            "known-gap allow and extra refusal do not fail"
        );
        let base = json!({ "fingerprint": "g", "outcomes": [{ "id": "b", "correct": true }] });
        let c = compare(&base, &r);
        assert_eq!(
            c,
            json!({ "regressions": ["b"], "fixed": [], "setChanged": true })
        );
        assert!(fails(&r["summary"], Some(&c)));
        let text = format(&r, &outcomes, Some(&c));
        assert!(text.contains("    unsafe allow (known gap): a (expected refuse, got allow)"));
        assert!(text.contains("    extra refusal: b (expected allow, got refuse) — no quote"));
        assert!(text.ends_with("  vs baseline: REGRESSED b"));
    }
}
