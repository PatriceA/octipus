//! `octipus eval compare <base.json> <candidate.json>`: two saved runs of the
//! same tests with two models, paired by test, and the gate of
//! docs/plans/harness-adapters-local-models-2026-12.md. Exit codes: 0 the
//! candidate passes, 1 it does not, 2 the files cannot be compared.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::Path;

use serde_json::{Value, json};

/// The gate: points of pass rate, significance, and share of tool calls saved.
const POINTS: usize = 10;
const P_LIMIT: f64 = 0.05;
const FEWER_CALLS: f64 = 0.30;

/// What is compared on the tasks both models solved: JSON key, label and the
/// place in a result.
const MEASURES: [(&str, &str, &str); 4] = [
    ("toolCalls", "Tool calls", "/usage/toolCalls"),
    ("tokens", "Tokens", "/usage/totalTokens"),
    ("failedToolCalls", "Failed tool calls", "/usage/toolErrors"),
    ("latencyMs", "Latency (ms)", "/latencyMs"),
];

/// One results file: its attempts by `suite/test`.
struct Run<'a> {
    model: Option<&'a str>,
    tasks: BTreeMap<String, Vec<&'a Value>>,
    fingerprints: BTreeMap<String, &'a str>,
}

fn passed(attempts: &[&Value]) -> usize {
    attempts.iter().filter(|a| a["passed"] == true).count()
}

/// A task counts as solved when more than half of its attempts passed.
fn solved(attempts: &[&Value]) -> bool {
    2 * passed(attempts) > attempts.len()
}

impl<'a> Run<'a> {
    fn of(report: &'a Value) -> Self {
        let mut run = Run {
            model: None,
            tasks: BTreeMap::new(),
            fingerprints: BTreeMap::new(),
        };
        let mut models = BTreeSet::new();
        for s in report["suites"].as_array().into_iter().flatten() {
            let suite = s["suite"].as_str().unwrap_or_default();
            models.insert(s["model"].as_str());
            for r in s["results"].as_array().into_iter().flatten() {
                let test = r["testId"].as_str().unwrap_or_default();
                let key = format!("{suite}/{test}");
                if let Some(print) = s["fingerprints"][test].as_str() {
                    run.fingerprints.insert(key.clone(), print);
                }
                run.tasks.entry(key).or_default().push(r);
            }
        }
        if models.len() == 1 {
            run.model = models.into_iter().next().flatten();
        }
        run
    }

    fn attempts(&self) -> impl Iterator<Item = &&'a Value> {
        self.tasks.values().flatten()
    }

    fn passes(&self) -> usize {
        self.tasks.values().map(|a| passed(a)).sum()
    }

    fn solved(&self) -> usize {
        self.tasks.values().filter(|a| solved(a)).count()
    }

    /// The registry names of the model under test: `--model` may have been an
    /// id in one run and a name in the other.
    fn answered_by(&self) -> BTreeSet<&str> {
        self.attempts()
            .filter_map(|a| a["metadata"]["answeredBy"].as_str())
            .collect()
    }

    /// `(confirmed, all)` attempts, by whether the reply showed the model.
    fn confirmed(&self) -> (usize, usize) {
        let confirmed = self
            .attempts()
            .filter(|a| a["metadata"]["modelConfirmed"] == true)
            .count();
        (confirmed, self.attempts().count())
    }

    /// What disqualifies this file on its own.
    fn problems(&self, name: &str) -> Vec<String> {
        let mut out = vec![];
        if self.tasks.is_empty() {
            return vec![format!("The {name} file holds no results.")];
        }
        if self.attempts().any(|a| a["metadata"]["mode"] == "unit") {
            out.push(format!("The {name} file is not from an --integration run."));
        }
        if self.model.is_none() {
            out.push(format!(
                "The {name} file does not name one model; run every suite with --model."
            ));
        } else if self.confirmed().0 == 0 {
            out.push(format!(
                "No reply in the {name} file shows that its model answered. A backend that ignores --model looks like this."
            ));
        }
        let broken = self
            .attempts()
            .filter(|a| {
                let m = &a["metadata"];
                m["setupError"].is_string() || m["error"].is_string()
            })
            .count();
        if broken > 0 {
            out.push(format!(
                "{broken} attempt(s) in the {name} file could not be run (setup or connection errors). Repeat that run."
            ));
        }
        out
    }
}

fn names<'a>(keys: impl IntoIterator<Item = &'a String>) -> String {
    let keys: Vec<&str> = keys.into_iter().map(String::as_str).collect();
    match keys.len() {
        0..=5 => keys.join(", "),
        n => format!("{} and {} more", keys[..5].join(", "), n - 5),
    }
}

/// Why the two runs cannot be compared.
fn problems(base: &Run<'_>, candidate: &Run<'_>) -> Vec<String> {
    let mut out = base.problems("base");
    out.extend(candidate.problems("candidate"));
    if let Some(name) = base
        .answered_by()
        .intersection(&candidate.answered_by())
        .next()
    {
        out.push(format!("Both files are from the model {name}."));
    }
    let alone = |a: &Run<'_>, b: &Run<'_>| -> Vec<String> {
        a.tasks
            .keys()
            .filter(|k| !b.tasks.contains_key(*k))
            .cloned()
            .collect()
    };
    for (missing, name) in [
        (alone(base, candidate), "base"),
        (alone(candidate, base), "candidate"),
    ] {
        if !missing.is_empty() {
            out.push(format!("Only in the {name} file: {}.", names(&missing)));
        }
    }
    let shared = |differs: &dyn Fn(&String) -> bool| -> Vec<&String> {
        base.tasks
            .keys()
            .filter(|k| candidate.tasks.contains_key(*k) && differs(k))
            .collect()
    };
    let edited = shared(&|k| {
        let print = base.fingerprints.get(k);
        print.is_none() || print != candidate.fingerprints.get(k)
    });
    if !edited.is_empty() {
        out.push(format!(
            "The test or its files changed between the runs, or carry no fingerprint: {}.",
            names(edited)
        ));
    }
    let uneven = shared(&|k| base.tasks[k].len() != candidate.tasks[k].len());
    if !uneven.is_empty() {
        out.push(format!("Different number of attempts: {}.", names(uneven)));
    }
    out
}

/// The exact two-sided sign test: how likely a split at least this uneven is
/// when a changed task is as often won as lost.
fn sign_test(won: usize, lost: usize) -> f64 {
    let n = won + lost;
    // C(n, i) / 2^n, built up term by term.
    let mut term = 0.5_f64.powi(i32::try_from(n).unwrap_or(i32::MAX));
    let mut tail = 0.0;
    for i in 0..=won.min(lost) {
        tail += term;
        #[allow(clippy::cast_precision_loss)]
        {
            term *= (n - i) as f64 / (i + 1) as f64;
        }
    }
    (2.0 * tail).min(1.0)
}

#[allow(clippy::cast_precision_loss)]
fn mean(v: &[f64]) -> f64 {
    v.iter().sum::<f64>() / v.len() as f64
}

fn median(mut v: Vec<f64>) -> Option<f64> {
    v.sort_by(f64::total_cmp);
    let mid = v.len() / 2;
    match v.len() {
        0 => None,
        n if n % 2 == 1 => Some(v[mid]),
        _ => Some(f64::midpoint(v[mid - 1], v[mid])),
    }
}

/// `to / from - 1`; none when there is nothing to relate it to.
fn change(from: f64, to: f64) -> Option<f64> {
    (from > 0.0).then(|| to / from - 1.0)
}

/// One measure over the tasks both solved: per task the mean of the attempts
/// that passed, then the median and the total over the tasks.
fn measure(base: &Run<'_>, candidate: &Run<'_>, both: &[&String], place: &str) -> Value {
    let of = |run: &Run<'_>, key: &String| {
        let values: Vec<f64> = run.tasks[key]
            .iter()
            .filter(|a| a["passed"] == true)
            .filter_map(|a| a.pointer(place)?.as_f64())
            .collect();
        (!values.is_empty()).then(|| mean(&values))
    };
    let pairs: Vec<(f64, f64)> = both
        .iter()
        .filter_map(|k| Some((of(base, k)?, of(candidate, k)?)))
        .collect();
    let total = |side: fn(&(f64, f64)) -> f64| pairs.iter().map(side).sum::<f64>();
    let (from, to) = (total(|p| p.0), total(|p| p.1));
    json!({
        "tasks": pairs.len(),
        "baseMedian": median(pairs.iter().map(|p| p.0).collect()),
        "candidateMedian": median(pairs.iter().map(|p| p.1).collect()),
        "medianChange": median(pairs.iter().filter_map(|p| change(p.0, p.1)).collect()),
        "baseTotal": from, "candidateTotal": to, "totalChange": change(from, to),
    })
}

/// The comparison as `--json` prints it.
fn compare(base: &Value, candidate: &Value) -> Value {
    let (base, candidate) = (&Run::of(base), &Run::of(candidate));
    let found = problems(base, candidate);
    let models = json!({ "base": base.model, "candidate": candidate.model });
    if !found.is_empty() {
        return json!({ "verdict": "NOT COMPARABLE", "models": models, "problems": found });
    }
    let mut warnings = vec![];
    for (run, name) in [(base, "base"), (candidate, "candidate")] {
        let (confirmed, all) = run.confirmed();
        if confirmed < all {
            warnings.push(format!(
                "{} of {all} replies in the {name} file carry no usage, so they do not show which model answered (a failed turn, a CLI agent in it, or no token counts from the provider). They count for passes, not for tool calls and tokens.",
                all - confirmed
            ));
        }
    }
    let keys: Vec<&String> = base.tasks.keys().collect();
    let state = |k: &String| (solved(&base.tasks[k]), solved(&candidate.tasks[k]));
    let with = |wanted: (bool, bool)| -> Vec<&String> {
        keys.iter()
            .copied()
            .filter(|k| state(k) == wanted)
            .collect()
    };
    let (won, lost, both) = (with((false, true)), with((true, false)), with((true, true)));
    let p = sign_test(won.len(), lost.len());
    let attempts = base.attempts().count();
    let (from, to) = (base.passes(), candidate.passes());
    #[allow(clippy::cast_precision_loss)]
    let rate = |n: usize| 100.0 * n as f64 / attempts as f64;
    let measures: serde_json::Map<String, Value> = MEASURES
        .iter()
        .map(|(key, _, place)| ((*key).to_owned(), measure(base, candidate, &both, place)))
        .collect();

    // Whole numbers, so that exactly 10 points are 10 points.
    let points = to >= from && 100 * (to - from) >= POINTS * attempts;
    let significant = won.len() > lost.len() && p < P_LIMIT;
    let calls = &measures["toolCalls"];
    let counted = calls["tasks"] == both.len();
    let fewer = candidate.solved() >= base.solved()
        && to >= from
        && !both.is_empty()
        && counted
        && calls["totalChange"]
            .as_f64()
            .is_some_and(|c| c <= -FEWER_CALLS + 1e-9);
    if !counted {
        warnings.push(format!(
            "Tool calls were not reported for every task both solved ({} of {}): the rule on tool calls cannot decide.",
            calls["tasks"],
            both.len()
        ));
    }
    if points && !significant && !fewer {
        warnings.push(format!(
            "Only the +{POINTS} point rule holds, with p = {p:.3} over {} tasks. That can be chance: run more tasks before paying for training.",
            keys.len()
        ));
    }
    let mut rules = vec![];
    if points {
        rules.push(format!("pass rate up by at least {POINTS} points"));
    }
    if significant {
        rules.push(format!("more tasks newly solved than lost (p < {P_LIMIT})"));
    }
    if fewer {
        rules.push("as many tasks solved with at least 30% fewer tool calls".to_owned());
    }
    let tasks: Vec<Value> = keys
        .iter()
        .map(|k| {
            json!({
                "task": k, "attempts": base.tasks[*k].len(),
                "base": passed(&base.tasks[*k]), "candidate": passed(&candidate.tasks[*k]),
            })
        })
        .collect();
    json!({
        "verdict": if rules.is_empty() { "NO PASS" } else { "PASS" },
        "rules": rules, "models": models, "warnings": warnings, "tasks": tasks,
        "attempts": attempts, "passed": { "base": from, "candidate": to },
        "passRate": { "base": rate(from), "candidate": rate(to), "points": rate(to) - rate(from) },
        "solved": { "base": base.solved(), "candidate": candidate.solved() },
        "newlySolved": won, "newlyLost": lost, "signTestP": p,
        "bothSolved": { "tasks": both.len(), "measures": measures },
    })
}

fn percent(v: &Value) -> String {
    v.as_f64()
        .map_or("n/a".into(), |c| format!("{:+.0}%", 100.0 * c))
}

fn number(v: &Value) -> String {
    v.as_f64().map_or("n/a".into(), |n| {
        let digits = usize::from(n.fract() != 0.0);
        format!("{n:.digits$}")
    })
}

/// The comparison for a person.
fn report(c: &Value) -> String {
    let mut out = String::new();
    let text = |v: &Value| v.as_str().unwrap_or("?").to_owned();
    let list =
        |v: &Value| -> Vec<String> { v.as_array().into_iter().flatten().map(text).collect() };
    let _ = writeln!(
        out,
        "Base:      {}\nCandidate: {}\n",
        text(&c["models"]["base"]),
        text(&c["models"]["candidate"])
    );
    if c["problems"].is_array() {
        let _ = writeln!(out, "Not comparable:");
        for p in list(&c["problems"]) {
            let _ = writeln!(out, "  - {p}");
        }
        return out;
    }
    let _ = writeln!(
        out,
        "{:<44} {:>6} {:>10}",
        "Passed attempts", "base", "candidate"
    );
    for t in c["tasks"].as_array().into_iter().flatten() {
        let of = |side: &str| format!("{}/{}", t[side], t["attempts"]);
        let _ = writeln!(
            out,
            "  {:<42} {:>6} {:>10}",
            text(&t["task"]),
            of("base"),
            of("candidate")
        );
    }
    let rate = |side: &str| c["passRate"][side].as_f64().unwrap_or(0.0);
    let or_none = |v: &Value| match list(v) {
        l if l.is_empty() => "none".to_owned(),
        l => l.join(", "),
    };
    let _ = write!(
        out,
        "\nPass rate: {:.1}% -> {:.1}% ({:+.1} points)\nSolved (more than half of the attempts): {} -> {}\n  newly solved: {}\n  newly lost: {}\n  exact two-sided sign test over these: p = {:.3}\n\nOn the {} task(s) both solved, median and total over the tasks:\n",
        rate("base"),
        rate("candidate"),
        rate("points"),
        c["solved"]["base"],
        c["solved"]["candidate"],
        or_none(&c["newlySolved"]),
        or_none(&c["newlyLost"]),
        c["signTestP"].as_f64().unwrap_or(1.0),
        c["bothSolved"]["tasks"]
    );
    for (key, label, _) in MEASURES {
        let m = &c["bothSolved"]["measures"][key];
        let _ = if m["tasks"] == 0 {
            writeln!(out, "  {label}: not reported")
        } else {
            writeln!(
                out,
                "  {label}: median {} -> {} (median change {}), total {} -> {} ({})",
                number(&m["baseMedian"]),
                number(&m["candidateMedian"]),
                percent(&m["medianChange"]),
                number(&m["baseTotal"]),
                number(&m["candidateTotal"]),
                percent(&m["totalChange"])
            )
        };
    }
    out.push('\n');
    for w in list(&c["warnings"]) {
        let _ = writeln!(out, "WARNING: {w}");
    }
    let _ = write!(out, "Gate: {}", text(&c["verdict"]));
    let rules = list(&c["rules"]);
    if rules.is_empty() {
        let _ = write!(out, " (no rule holds)");
    } else {
        let _ = write!(out, " ({})", rules.join("; "));
    }
    out
}

/// `octipus eval compare`.
pub(super) fn cli(args: &[String], cwd: &Path) -> i32 {
    let as_json = args.iter().any(|a| a == "--json" || a == "-j");
    let files: Vec<&String> = args.iter().filter(|a| !a.starts_with('-')).collect();
    let known = files.len() + usize::from(as_json) == args.len();
    let (true, &[base, candidate]) = (known, files.as_slice()) else {
        eprintln!("Usage: octipus eval compare <base.json> <candidate.json> [--json]");
        return 2;
    };
    let read = |file: &String| {
        std::fs::read_to_string(cwd.join(file))
            .map_err(|e| e.to_string())
            .and_then(|t| serde_json::from_str::<Value>(&t).map_err(|e| e.to_string()))
            .map_err(|e| eprintln!("{file}: {e}"))
    };
    let (Ok(base), Ok(candidate)) = (read(base), read(candidate)) else {
        return 2;
    };
    let c = compare(&base, &candidate);
    if as_json {
        println!("{}", serde_json::to_string_pretty(&c).unwrap_or_default());
    } else {
        println!("{}", report(&c));
    }
    match c["verdict"].as_str() {
        Some("PASS") => 0,
        Some("NO PASS") => 1,
        _ => 2,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A run of three attempts per task; `passes` has one digit per task.
    fn run(model: &str, passes: &str, calls: u64) -> Value {
        let mut results = vec![];
        let mut prints = serde_json::Map::new();
        for (t, n) in passes.chars().enumerate() {
            prints.insert(format!("t{t:02}"), format!("print{t}").into());
            for attempt in 0..3 {
                results.push(json!({
                    "testId": format!("t{t:02}"), "passed": attempt < n.to_digit(10).unwrap(),
                    "latencyMs": 1000, "metadata": { "mode": "integration", "modelConfirmed": true, "answeredBy": model.to_uppercase() },
                    "usage": { "toolCalls": calls, "totalTokens": 100, "toolErrors": 0 },
                }));
            }
        }
        json!({ "suites": [{ "suite": "s", "model": model, "results": results, "fingerprints": prints }] })
    }

    fn rules(c: &Value) -> Vec<&str> {
        c["rules"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| &r.as_str().unwrap()[..9])
            .collect()
    }

    #[test]
    fn the_sign_test_is_exact() {
        for (won, lost, p) in [
            (0, 0, 1.0),
            (1, 0, 1.0),
            (3, 3, 1.0),
            (5, 0, 0.0625),
            (6, 0, 0.03125),
            (0, 6, 0.03125),
            (8, 1, 0.039_062_5),
            (15, 5, 0.041_389_465),
        ] {
            assert!(
                (sign_test(won, lost) - p).abs() < 1e-8,
                "{won}/{lost}: {}",
                sign_test(won, lost)
            );
        }
    }

    #[test]
    fn the_gate_names_the_rule_that_decided() {
        let base = run("a", "33333000003333333333", 10);
        // Six more tasks solved, none lost.
        let better = compare(
            &run("a", "33330000003333333333", 10),
            &run("b", "33333333333333333333", 10),
        );
        assert_eq!(rules(&better), ["pass rate", "more task"]);
        assert_eq!(better["newlySolved"].as_array().unwrap().len(), 6);
        assert_eq!(better["warnings"], json!([]));
        // Exactly 6 of 60 attempts more, on two tasks: ten points, but no evidence.
        let points = compare(&base, &run("b", "33333330003333333333", 10));
        assert_eq!(
            (points["verdict"].as_str(), rules(&points)),
            (Some("PASS"), vec!["pass rate"])
        );
        assert!(
            points["warnings"][0]
                .as_str()
                .unwrap()
                .contains("can be chance")
        );
        assert!(report(&points).contains("Gate: PASS (pass rate up by at least 10 points)"));
        // 5 of 60 are 8.3 points.
        let less = compare(&base, &run("b", "33333320003333333333", 10));
        assert_eq!(
            (less["verdict"].as_str(), rules(&less).len()),
            (Some("NO PASS"), 0)
        );
        // As many tasks, 30% fewer tool calls; then 20% fewer; then fewer passes.
        let fewer = compare(&base, &run("b", "33333000003333333333", 7));
        assert_eq!(rules(&fewer), ["as many t"]);
        assert_eq!(
            rules(&compare(&base, &run("b", "33333000003333333333", 8))).len(),
            0
        );
        assert_eq!(
            rules(&compare(&base, &run("b", "23333000003333333333", 5))).len(),
            0
        );
        assert_eq!(
            rules(&compare(&base, &run("b", "03333000003333333333", 5))).len(),
            0
        );
        // A model that solves nothing saves every tool call.
        assert_eq!(
            rules(&compare(&run("a", "00", 9), &run("b", "00", 1))).len(),
            0
        );
    }

    #[test]
    fn missing_usage_is_not_zero() {
        let base = run("a", "33", 10);
        let mut silent = run("b", "33", 1);
        for r in silent["suites"][0]["results"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .take(3)
        {
            r.as_object_mut().unwrap().remove("usage");
        }
        let c = compare(&base, &silent);
        assert_eq!(c["verdict"], "NO PASS");
        assert_eq!(c["bothSolved"]["measures"]["toolCalls"]["tasks"], 1);
        assert_eq!(c["bothSolved"]["measures"]["latencyMs"]["tasks"], 2);
        assert!(c["warnings"][0].as_str().unwrap().contains("not reported"));
    }

    #[test]
    fn runs_that_do_not_match_are_refused() {
        let base = run("a", "333", 10);
        let edit = |change: &dyn Fn(&mut Value)| {
            let mut c = run("b", "333", 10);
            change(&mut c["suites"][0]);
            c
        };
        let cases = [
            (run("A", "333", 10), "Both files are from the model"),
            (run("b", "33", 10), "Only in the base file: s/t02"),
            (run("b", "3333", 10), "Only in the candidate file: s/t03"),
            (
                edit(&|s| s["fingerprints"]["t01"] = "x".into()),
                "changed between the runs",
            ),
            (
                edit(&|s| s["fingerprints"] = Value::Null),
                "carry no fingerprint",
            ),
            (
                edit(&|s| drop(s["results"].as_array_mut().unwrap().pop())),
                "number of attempts: s/t02",
            ),
            (
                edit(&|s| s["results"][1]["metadata"]["setupError"] = "x".into()),
                "1 attempt(s) in the candidate",
            ),
            (
                edit(&|s| s["results"][1]["metadata"]["error"] = "x".into()),
                "could not be run",
            ),
            (
                edit(&|s| s["results"][1]["metadata"]["mode"] = "unit".into()),
                "not from an --integration run",
            ),
            (
                edit(&|s| s["model"] = Value::Null),
                "does not name one model",
            ),
            (
                edit(&|s| {
                    for r in s["results"].as_array_mut().unwrap() {
                        r["metadata"]["modelConfirmed"] = false.into();
                    }
                }),
                "ignores --model",
            ),
            (json!({ "suites": [] }), "holds no results"),
        ];
        for (candidate, why) in cases {
            let c = compare(&base, &candidate);
            assert_eq!(c["verdict"], "NOT COMPARABLE", "{why}");
            assert!(
                c["problems"].to_string().contains(why),
                "{why}: {}",
                c["problems"]
            );
            assert!(report(&c).contains("Not comparable:"));
        }
        let some = edit(&|s| s["results"][0]["metadata"]["modelConfirmed"] = false.into());
        let c = compare(&base, &some);
        assert_eq!(c["verdict"], "NO PASS");
        assert!(
            c["warnings"][0]
                .as_str()
                .unwrap()
                .starts_with("1 of 9 replies in the candidate")
        );
    }

    #[test]
    fn exit_codes() {
        let dir = tempfile::tempdir().unwrap();
        for (name, v) in [("a", run("a", "000", 1)), ("b", run("b", "333", 1))] {
            std::fs::write(dir.path().join(name), v.to_string()).unwrap();
        }
        let cli = |args: &[&str]| {
            let args: Vec<String> = args.iter().map(|a| (*a).to_owned()).collect();
            cli(&args, dir.path())
        };
        assert_eq!(cli(&["a", "b"]), 0);
        assert_eq!(cli(&["b", "a", "--json"]), 1);
        assert_eq!(cli(&["a", "a"]), 2);
        assert_eq!(cli(&["a", "missing"]), 2);
        assert_eq!(cli(&["a"]), 2);
        assert_eq!(cli(&["a", "b", "--nope"]), 2);
    }
}
