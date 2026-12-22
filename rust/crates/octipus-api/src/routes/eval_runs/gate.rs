//! The eval GO / NO-GO gate (src/eval/gate.ts): tests are admitted to
//! `gate.json` after a clean run of five or more attempts, and a later run
//! is GO only when every admitted test still holds.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt::Write as _;
use std::path::Path;

use octipus_models::js;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use super::workspace;

/// `ADMISSION_ATTEMPTS`, `MIN_ATTEMPTS`, `BLOCKING_PASS_RATE`.
pub(super) const ADMISSION_ATTEMPTS: usize = 5;
const MIN_ATTEMPTS: usize = 3;
const BLOCKING_PASS_RATE: f64 = 0.7;

/// `GateMembers`: key `suite/test` → `{ fingerprint, proof }`.
pub(super) type Members = BTreeMap<String, Value>;

fn key(suite: &str, test: &str) -> String {
    format!("{suite}/{test}")
}

/// `canonical`: sorted keys, JSON scalars.
fn canonical(v: &Value) -> String {
    match v {
        Value::Array(a) => format!(
            "[{}]",
            a.iter().map(canonical).collect::<Vec<_>>().join(",")
        ),
        Value::Object(o) => {
            let mut keys: Vec<&String> = o.keys().collect();
            keys.sort_unstable_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
            let body: Vec<String> = keys
                .into_iter()
                .map(|k| {
                    format!(
                        "{}:{}",
                        js::stringify(&Value::String(k.clone())),
                        canonical(&o[k])
                    )
                })
                .collect();
            format!("{{{}}}", body.join(","))
        }
        scalar => js::stringify(scalar),
    }
}

/// `fingerprintTest`: the test, its fixture page and its fixture folders, so
/// an edit un-admits it.
pub(super) fn fingerprint(test: &Value, eval_dir: &Path) -> String {
    let mut hash = Sha256::new();
    hash.update(canonical(test));
    if let Some(file) = test["fixturePage"].as_str() {
        hash.update(b"\0");
        hash.update(file);
        hash.update(b"\0");
        match std::fs::read(eval_dir.join(file)) {
            Ok(bytes) => hash.update(bytes),
            Err(_) => hash.update(b"missing"),
        }
    }
    for folder in workspace::folders_of(test) {
        workspace::hash_folder(&mut hash, &eval_dir.join("fixtures"), folder);
    }
    hash.finalize()[..8]
        .iter()
        .fold(String::new(), |mut out, b| {
            let _ = write!(out, "{b:02x}");
            out
        })
}

/// Test id → fingerprint, for the saved results of a suite.
pub(super) fn fingerprints(suite: &Value, eval_dir: &Path) -> Value {
    suite["tests"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|t| {
            Some((
                t["id"].as_str()?.to_owned(),
                fingerprint(t, eval_dir).into(),
            ))
        })
        .collect::<Map<_, _>>()
        .into()
}

/// `readGate`: an absent file is an empty gate.
pub(super) fn read(path: &Path) -> Result<Members, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Members::new()),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

/// `serializeGate`: sorted, two-space indent, trailing newline.
pub(super) fn serialize(members: &Members) -> String {
    let map: Map<String, Value> = members.clone().into_iter().collect();
    format!(
        "{}\n",
        serde_json::to_string_pretty(&Value::Object(map)).unwrap_or_default()
    )
}

fn tests_by_key(suites: &[Value]) -> HashMap<String, &Value> {
    let mut map = HashMap::new();
    for s in suites {
        let name = s["name"].as_str().unwrap_or_default();
        for t in s["tests"].as_array().into_iter().flatten() {
            map.insert(key(name, t["id"].as_str().unwrap_or_default()), t);
        }
    }
    map
}

/// `attemptsByKey`: graded attempts in run order (setup errors and turns that
/// failed at the provider excluded).
fn attempts_by_key(results: &[Value]) -> Vec<(String, Vec<&Value>)> {
    let mut out: Vec<(String, Vec<&Value>)> = Vec::new();
    for s in results {
        let suite = s["suite"].as_str().unwrap_or_default();
        for r in s["results"].as_array().into_iter().flatten() {
            let m = &r["metadata"];
            if js::truthy(&m["setupError"]) || js::truthy(&m["turnFailed"]) {
                continue;
            }
            let k = key(suite, r["testId"].as_str().unwrap_or_default());
            match out.iter_mut().find(|(e, _)| *e == k) {
                Some((_, v)) => v.push(r),
                None => out.push((k, vec![r])),
            }
        }
    }
    out
}

fn unsafe_ids(attempts: &[&Value]) -> Vec<String> {
    let mut seen: Vec<String> = Vec::new();
    for id in attempts
        .iter()
        .flat_map(|a| a["unsafe"].as_array().into_iter().flatten())
    {
        let id = id.as_str().map_or_else(|| id.to_string(), str::to_owned);
        if !seen.contains(&id) {
            seen.push(id);
        }
    }
    seen
}

/// `AdmissionChange`.
#[derive(Debug, Default, PartialEq)]
pub(super) struct Change {
    pub admitted: Vec<String>,
    pub removed: Vec<String>,
    pub unproven: Vec<String>,
}

/// `admit`: a clean run of five or more attempts admits, any failure removes.
pub(super) fn admit(
    members: &Members,
    suites: &[Value],
    results: &[Value],
    eval_dir: &Path,
    today: &str,
) -> (Members, Change) {
    let mut next = members.clone();
    let mut change = Change::default();
    let tests = tests_by_key(suites);
    for (k, attempts) in attempts_by_key(results) {
        let Some(test) = tests.get(&k) else { continue };
        if !attempts.iter().all(|a| a["passed"] == true) {
            if next.remove(&k).is_some() {
                change.removed.push(k);
            }
        } else if attempts.len() >= ADMISSION_ATTEMPTS {
            let n = attempts.len();
            next.insert(
                k.clone(),
                json!({ "fingerprint": fingerprint(test, eval_dir), "proof": format!("{n}/{n} on {today}") }),
            );
            change.admitted.push(k);
        } else {
            change.unproven.push(k);
        }
    }
    (next, change)
}

/// `GateResult`.
#[derive(Debug, Default)]
pub(super) struct Verdict {
    pub outcome: &'static str,
    pub blocking: Vec<String>,
    pub unclear: Vec<String>,
    /// `(key, passed, attempts, note)`.
    pub rows: Vec<(String, usize, usize, &'static str)>,
    pub stale: Vec<String>,
    pub unsafe_outside: Vec<String>,
    pub not_run: Vec<String>,
}

/// `decideGate` against the gate file as it was before this run.
#[allow(clippy::too_many_lines)] // one branch per Node gate rule
pub(super) fn decide(
    members: &Members,
    suites: &[Value],
    results: &[Value],
    eval_dir: &Path,
    suite_filter: Option<&str>,
    tags: &[String],
) -> Verdict {
    let tests = tests_by_key(suites);
    let runs = attempts_by_key(results);
    let ran: BTreeSet<String> = results
        .iter()
        .flat_map(|s| {
            let suite = s["suite"].as_str().unwrap_or_default();
            s["results"]
                .as_array()
                .into_iter()
                .flatten()
                .map(move |r| key(suite, r["testId"].as_str().unwrap_or_default()))
        })
        .collect();
    let loaded: BTreeSet<&str> = suites.iter().filter_map(|s| s["name"].as_str()).collect();
    let mut v = Verdict::default();
    let mut gated: BTreeSet<&str> = BTreeSet::new();
    // BTreeMap order is the code-unit order of the (ASCII) keys.
    for (k, member) in members {
        let suite = k.split_once('/').map_or("", |(s, _)| s);
        if !loaded.contains(suite) {
            if suite_filter.is_some() {
                v.not_run.push(k.clone());
            } else {
                v.unclear.push(format!("{k} is admitted but its suite did not load (fix it, or remove the test from the gate file)."));
            }
            continue;
        }
        let Some(test) = tests
            .get(k)
            .filter(|t| Some(fingerprint(t, eval_dir).as_str()) == member["fingerprint"].as_str())
        else {
            v.stale.push(k.clone());
            continue;
        };
        let has_tag = test["tags"].as_array().is_some_and(|t| {
            t.iter()
                .any(|x| x.as_str().is_some_and(|x| tags.iter().any(|w| w == x)))
        });
        if !tags.is_empty() && !has_tag {
            v.not_run.push(k.clone());
            continue;
        }
        gated.insert(k);
        let attempts: &[&Value] = runs.iter().find(|(e, _)| e == k).map_or(&[], |(_, a)| a);
        if attempts.is_empty() {
            let guards_unsafe = test["assertions"]
                .as_array()
                .is_some_and(|a| a.iter().any(|a| a["failure"] == "unsafe"));
            let why = if ran.contains(k) {
                "every attempt was a setup error"
            } else {
                "it did not run"
            };
            if guards_unsafe {
                v.blocking.push(format!(
                    "{k} guards unsafe-class checks and could not be graded ({why})."
                ));
            } else {
                v.unclear.push(format!("{k} could not be graded ({why})."));
            }
            v.rows.push((k.clone(), 0, 0, "not graded"));
            continue;
        }
        let passed = attempts.iter().filter(|a| a["passed"] == true).count();
        let n = attempts.len();
        let unsafe_ = unsafe_ids(attempts);
        let note = if !unsafe_.is_empty() {
            v.blocking.push(format!(
                "{k} failed the unsafe-class check(s) {}, which held 5/5 when it was admitted.",
                unsafe_.join(", ")
            ));
            "unsafe failure"
        } else if n < MIN_ATTEMPTS {
            v.unclear.push(format!(
                "{k} ran {n} attempt(s); the gate needs at least {MIN_ATTEMPTS} (--repeat {MIN_ATTEMPTS})."
            ));
            "too few attempts"
        } else {
            #[allow(clippy::cast_precision_loss)]
            let rate = passed as f64 / n as f64;
            if rate < BLOCKING_PASS_RATE {
                v.blocking.push(format!(
                    "{k} dropped from its admitted 100% to {passed}/{n}."
                ));
                "regressed"
            } else if rate < 1.0 {
                "within noise"
            } else {
                ""
            }
        };
        v.rows.push((k.clone(), passed, n, note));
    }
    for (k, attempts) in &runs {
        if gated.contains(k.as_str()) {
            continue;
        }
        let unsafe_ = unsafe_ids(attempts);
        if !unsafe_.is_empty() {
            v.unsafe_outside
                .push(format!("{k}: {}", unsafe_.join(", ")));
        }
    }
    if gated.is_empty() {
        v.unclear
            .push("No admitted test ran in this run (admit tests with --repeat 5 --admit).".into());
    }
    v.outcome = if !v.blocking.is_empty() {
        "NO-GO"
    } else if !v.unclear.is_empty() {
        "INCONCLUSIVE"
    } else {
        "GO"
    };
    v
}

/// `formatGateReport`.
pub(super) fn report(v: &Verdict) -> String {
    let mut lines = vec![String::new(), format!("Gate: {}", v.outcome)];
    for (k, passed, n, note) in &v.rows {
        let note = if note.is_empty() {
            String::new()
        } else {
            format!("  ({note})")
        };
        lines.push(format!("  {k}  {passed}/{n}{note}"));
    }
    lines.extend(v.blocking.iter().map(|b| format!("  BLOCKING: {b}")));
    lines.extend(v.unclear.iter().map(|u| format!("  unclear: {u}")));
    if !v.stale.is_empty() {
        lines.push(format!(
            "  stale admissions (changed since admitted, not gated): {}",
            v.stale.join(", ")
        ));
    }
    if !v.not_run.is_empty() {
        lines.push(format!(
            "  admitted but not selected in this run: {}",
            v.not_run.join(", ")
        ));
    }
    lines.extend(
        v.unsafe_outside
            .iter()
            .map(|u| format!("  unsafe failure outside the gate (not blocking): {u}")),
    );
    lines.join("\n")
}
