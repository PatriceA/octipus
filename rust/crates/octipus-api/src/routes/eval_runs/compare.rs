//! `octipus eval compare <base.json> <candidate.json>`: two saved runs of the
//! same tests with two models, paired by test, and the gate of
//! docs/plans/harness-adapters-local-models-2026-12.md. Exit codes: 0 the
//! candidate passes, 1 it does not, 2 the files cannot be compared or do not
//! decide it.
//!
//! PASS must mean that the candidate is better. An attempt that does not show
//! what its model can do (the provider failed, or the reply does not say who
//! answered) is open: the gate has to hold however the open ones are counted.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::Path;

use serde_json::{Value, json};

/// The gate: points of pass rate, significance, and share of tool calls saved.
const POINTS: usize = 10;
const P_LIMIT: f64 = 0.05;
const FEWER_CALLS: f64 = 0.30;
/// The rule on tool calls: how many tasks both must have solved, how many are
/// still a small base, and the share of the attempts on them, in percent, that
/// must report usage.
const MIN_TASKS: usize = 5;
const SMALL_BASE: usize = 10;
const MIN_REPORTED: usize = 80;

/// What is compared on the tasks both models solved: JSON key, label and the
/// place in a result.
const MEASURES: [(&str, &str, &str); 4] = [
    ("toolCalls", "Tool calls", "/usage/toolCalls"),
    ("tokens", "Tokens", "/usage/totalTokens"),
    ("failedToolCalls", "Failed tool calls", "/usage/toolErrors"),
    ("latencyMs", "Latency (ms)", "/latencyMs"),
];

/// One attempt of a results file.
#[derive(Clone)]
struct Attempt<'a> {
    raw: &'a Value,
    passed: bool,
    /// Why its outcome says nothing certain about the model.
    open: Option<String>,
}

impl<'a> Attempt<'a> {
    fn of(raw: &'a Value) -> Self {
        let m = &raw["metadata"];
        let open = if let Some(reply) = m["turnFailed"].as_str() {
            Some(format!("turn failed: {reply}"))
        } else if m["modelConfirmed"] == true || cut_off(raw) || broken_call(raw) {
            None
        } else {
            Some("the reply does not show which model answered".to_owned())
        };
        Self {
            raw,
            passed: raw["passed"] == true,
            open,
        }
    }

    /// The models of its turn, child agents included.
    fn models(&self) -> impl Iterator<Item = &'a str> + use<'a> {
        let models = self.raw["usage"]["models"].as_array();
        models.into_iter().flatten().filter_map(Value::as_str)
    }
}

/// Did the harness end the turn? That is a failure of the model under test, not
/// an unknown: it was too slow, or asked instead of working.
fn cut_off(raw: &Value) -> bool {
    let m = &raw["metadata"];
    m["timedOut"] == true || m["askedUser"] == true
}

/// Did the turn end at a tool call that could not be read? No usage says which
/// model wrote it, but only the one under test ends the turn that way: a child's
/// failure goes back to its parent.
fn broken_call(raw: &Value) -> bool {
    raw["metadata"]["brokenCall"].is_string()
}

/// One results file: its attempts by `suite/test`.
#[derive(Clone)]
struct Run<'a> {
    model: Option<&'a str>,
    tasks: BTreeMap<String, Vec<Attempt<'a>>>,
    fingerprints: BTreeMap<String, &'a str>,
    /// `--turn-timeout` of every suite.
    timeouts: BTreeSet<Option<u64>>,
}

fn passed(attempts: &[Attempt<'_>]) -> usize {
    attempts.iter().filter(|a| a.passed).count()
}

/// A task counts as solved when more than half of its attempts passed.
fn solved(attempts: &[Attempt<'_>]) -> bool {
    2 * passed(attempts) > attempts.len()
}

impl<'a> Run<'a> {
    fn of(report: &'a Value) -> Self {
        let mut run = Run {
            model: None,
            tasks: BTreeMap::new(),
            fingerprints: BTreeMap::new(),
            timeouts: BTreeSet::new(),
        };
        let mut models = BTreeSet::new();
        for s in report["suites"].as_array().into_iter().flatten() {
            let suite = s["suite"].as_str().unwrap_or_default();
            models.insert(s["model"].as_str());
            run.timeouts.insert(s["turnTimeoutSeconds"].as_u64());
            for r in s["results"].as_array().into_iter().flatten() {
                let test = r["testId"].as_str().unwrap_or_default();
                let key = format!("{suite}/{test}");
                if let Some(print) = s["fingerprints"][test].as_str() {
                    run.fingerprints.insert(key.clone(), print);
                }
                run.tasks.entry(key).or_default().push(Attempt::of(r));
            }
        }
        if models.len() == 1 {
            run.model = models.into_iter().next().flatten();
        }
        run
    }

    fn attempts(&self) -> impl Iterator<Item = &Attempt<'a>> {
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
    fn answered_by(&self) -> BTreeSet<&'a str> {
        self.attempts()
            .filter_map(|a| a.raw["metadata"]["answeredBy"].as_str())
            .collect()
    }

    /// The other models of its turns, with the number of attempts.
    fn helpers(&self) -> BTreeMap<&'a str, usize> {
        let tested = self.answered_by();
        let mut out = BTreeMap::new();
        for a in self.attempts() {
            let used: BTreeSet<&str> = a.models().filter(|m| !tested.contains(m)).collect();
            for m in used {
                *out.entry(m).or_default() += 1;
            }
        }
        out
    }

    /// An attempt helped by a model that never took part in the `other` run
    /// does not show what the tested model can do.
    fn open_foreign(&mut self, other: &Run<'_>) {
        let known: BTreeSet<&str> = other
            .attempts()
            .chain(self.attempts())
            .filter_map(|a| a.raw["metadata"]["answeredBy"].as_str())
            .chain(other.attempts().flat_map(Attempt::models))
            .collect();
        for a in self.tasks.values_mut().flatten() {
            if a.open.is_none()
                && let Some(m) = a.models().find(|m| !known.contains(m))
            {
                a.open = Some(format!("{m} took part, which never does in the other file"));
            }
        }
    }

    /// The run with every open attempt counted as `outcome`.
    fn with_open(&self, outcome: bool) -> Self {
        let mut run = self.clone();
        for a in run.tasks.values_mut().flatten() {
            if a.open.is_some() {
                a.passed = outcome;
            }
        }
        run
    }

    /// The open attempts by reason, as `suite/test #1 #2`.
    fn open(&self) -> Value {
        let mut out: BTreeMap<String, (usize, Vec<String>)> = BTreeMap::new();
        for (task, attempts) in &self.tasks {
            let mut found: BTreeMap<String, Vec<String>> = BTreeMap::new();
            for (i, a) in attempts.iter().enumerate() {
                if let Some(why) = &a.open {
                    let n = a.raw["attempt"].as_u64().unwrap_or(i as u64 + 1);
                    let why = why.chars().take(160).collect();
                    found.entry(why).or_default().push(format!("#{n}"));
                }
            }
            for (why, numbers) in found {
                let (count, places) = out.entry(why).or_default();
                *count += numbers.len();
                places.push(format!("{task} {}", numbers.join(" ")));
            }
        }
        out.into_iter()
            .map(|(why, (n, places))| json!({ "why": why, "attempts": n, "where": places }))
            .collect()
    }

    /// What disqualifies this file on its own.
    fn problems(&self, name: &str) -> Vec<String> {
        let mut out = vec![];
        if self.tasks.is_empty() {
            return vec![format!("The {name} file holds no results.")];
        }
        if self.attempts().any(|a| a.raw["metadata"]["mode"] == "unit") {
            out.push(format!("The {name} file is not from an --integration run."));
        }
        if self.model.is_none() {
            out.push(format!(
                "The {name} file does not name one model; run every suite with --model."
            ));
        } else if self.answered_by().is_empty() {
            out.push(format!(
                "No reply in the {name} file shows that its model answered. A backend that ignores --model looks like this."
            ));
        }
        let broken = self
            .attempts()
            .filter(|a| {
                let m = &a.raw["metadata"];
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
    if base.timeouts != candidate.timeouts {
        out.push("The runs had different --turn-timeout values.".into());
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
    (from > 0.0).then_some(to / from - 1.0)
}

/// One measure over the tasks both solved: per task the mean of the attempts
/// that passed, then the median and the total over the tasks.
fn measure(base: &Run<'_>, candidate: &Run<'_>, both: &[&String], place: &str) -> Value {
    let of = |run: &Run<'_>, key: &String| {
        let values: Vec<f64> = run.tasks[key]
            .iter()
            .filter(|a| a.passed)
            .filter_map(|a| a.raw.pointer(place)?.as_f64())
            .filter(|n| *n >= 0.0)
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

/// The gate over two runs of the same tests, and the numbers it rests on.
struct Gate {
    /// The rules that hold.
    rules: Vec<String>,
    warnings: Vec<String>,
    /// Why a rule that nearly holds does not count.
    notes: Vec<String>,
    numbers: Value,
}

impl Gate {
    fn passes(&self) -> bool {
        !self.rules.is_empty()
    }
}

/// Why fewer tool calls do not count; empty when they do.
fn calls_refused(
    base: &Run<'_>,
    candidate: &Run<'_>,
    both: &[&String],
    calls: &Value,
) -> Vec<String> {
    let mut out = vec![];
    if candidate.solved() < base.solved() {
        out.push(format!(
            "fewer tasks are solved ({} -> {})",
            base.solved(),
            candidate.solved()
        ));
    }
    if candidate.passes() < base.passes() {
        out.push(format!(
            "{} attempt(s) fewer passed",
            base.passes() - candidate.passes()
        ));
    }
    for (key, what) in [
        ("totalChange", "in total"),
        ("medianChange", "in the median task"),
    ] {
        if calls[key].as_f64().is_none_or(|c| c > -FEWER_CALLS + 1e-9) {
            out.push(format!(
                "the change {what} is {}, not -30%",
                percent(&calls[key])
            ));
        }
    }
    if both.len() < MIN_TASKS {
        out.push(format!(
            "only {} task(s) are solved by both, {MIN_TASKS} are needed",
            both.len()
        ));
    }
    if calls["tasks"] != both.len() {
        out.push(format!(
            "they are reported for {} of the {} tasks both solved",
            calls["tasks"],
            both.len()
        ));
    }
    for (run, name) in [(base, "base"), (candidate, "candidate")] {
        let on_both = || both.iter().flat_map(|k| &run.tasks[*k]);
        let reported = on_both()
            .filter(|a| a.raw["usage"]["toolCalls"].is_number())
            .count();
        let all = on_both().count();
        if 100 * reported < MIN_REPORTED * all {
            out.push(format!(
                "only {reported} of the {all} attempts of the {name} on these tasks report them, {MIN_REPORTED}% are needed"
            ));
        }
    }
    out
}

fn gate(base: &Run<'_>, candidate: &Run<'_>) -> Gate {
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
    let (mut rules, mut warnings, mut notes) = (vec![], vec![], vec![]);

    // Whole numbers, so that exactly 10 points are 10 points.
    if to >= from && 100 * (to - from) >= POINTS * attempts {
        if candidate.solved() >= base.solved() {
            rules.push(format!("pass rate up by at least {POINTS} points"));
        } else {
            notes.push(format!(
                "The pass rate is up by at least {POINTS} points, but this does not count: fewer tasks are solved ({} -> {}).",
                base.solved(),
                candidate.solved()
            ));
        }
    }
    if won.len() > lost.len() && p < P_LIMIT {
        if to >= from {
            rules.push(format!("more tasks newly solved than lost (p < {P_LIMIT})"));
        } else {
            notes.push(format!(
                "More tasks are newly solved than lost (p = {p:.3}), but this does not count: {} attempt(s) fewer passed.",
                from - to
            ));
        }
    }
    if rules.len() == 1 && p >= P_LIMIT {
        warnings.push(format!(
            "The +{POINTS} point rule holds without evidence from the tasks solved: p = {p:.3} over {} tasks. That can be chance: run more tasks before paying for training.",
            keys.len()
        ));
    }
    let calls = &measures["toolCalls"];
    let fewer = |key: &str| {
        calls[key]
            .as_f64()
            .is_some_and(|c| c <= -FEWER_CALLS + 1e-9)
    };
    if fewer("totalChange") || fewer("medianChange") {
        let refused = calls_refused(base, candidate, &both, calls);
        if refused.is_empty() {
            rules.push("as many tasks solved with at least 30% fewer tool calls".to_owned());
            if both.len() < SMALL_BASE {
                warnings.push(format!(
                    "The rule on tool calls rests on {} tasks only.",
                    both.len()
                ));
            }
        } else {
            notes.push(format!(
                "Tool calls on the tasks both solved: {} in total, {} in the median task, but this does not count: {}.",
                percent(&calls["totalChange"]),
                percent(&calls["medianChange"]),
                refused.join("; ")
            ));
        }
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
    Gate {
        rules,
        warnings,
        notes,
        numbers: json!({
            "tasks": tasks,
            "attempts": attempts, "passed": { "base": from, "candidate": to },
            "passRate": { "base": rate(from), "candidate": rate(to), "points": rate(to) - rate(from) },
            "solved": { "base": base.solved(), "candidate": candidate.solved() },
            "newlySolved": won, "newlyLost": lost, "signTestP": p,
            "bothSolved": { "tasks": both.len(), "measures": measures },
        }),
    }
}

/// What a reader has to know about the two runs, whatever the gate says.
fn remarks(runs: [(&Run<'_>, &str); 2]) -> Vec<String> {
    let mut out = vec![];
    for (run, name) in runs {
        let helpers: Vec<String> = run
            .helpers()
            .iter()
            .map(|(m, n)| format!("{m} in {n}"))
            .collect();
        if !helpers.is_empty() {
            out.push(format!(
                "Other models took part in attempts of the {name} file: {}. Child agents use the model of their lane; what they did is not the work of {}. Bind the lanes to the model under test.",
                helpers.join(", "),
                run.model.unwrap_or("?")
            ));
        }
        let cut = run.attempts().filter(|a| cut_off(a.raw)).count();
        if cut > 0 {
            out.push(format!(
                "{cut} attempt(s) in the {name} file were ended by the harness (turn too long, or waiting for the user) and count as failed."
            ));
        }
        let broken = run.attempts().filter(|a| broken_call(a.raw)).count();
        if broken > 0 {
            out.push(format!(
                "{broken} attempt(s) in the {name} file broke off at a tool call that could not be read and count as failed. If the server's tool-call parser does not fit the model, that is the cause, not the model."
            ));
        }
        let repeated = run
            .attempts()
            .filter(|a| a.raw["metadata"]["failedTurns"].is_array())
            .count();
        if repeated > 0 {
            out.push(format!(
                "{repeated} attempt(s) in the {name} file had to be repeated because the turn failed."
            ));
        }
    }
    let (base, all) = (runs[0].0.passes(), runs[0].0.attempts().count());
    if 100 * (all - base) < POINTS * all {
        out.push(format!(
            "The base passed {base} of {all} attempts: +{POINTS} points are out of reach, only the other rules can decide. Harder tasks would show more."
        ));
    }
    out
}

/// The comparison as `--json` prints it.
fn compare(base: &Value, candidate: &Value) -> Value {
    let (mut base, mut candidate) = (Run::of(base), Run::of(candidate));
    let found = problems(&base, &candidate);
    let models = json!({ "base": base.model, "candidate": candidate.model });
    if !found.is_empty() {
        return json!({ "verdict": "NOT COMPARABLE", "models": models, "problems": found });
    }
    base.open_foreign(&candidate);
    candidate.open_foreign(&base);
    // The open attempts at their worst for the candidate, as they were
    // recorded, and at their best for it.
    let worst = gate(&base.with_open(true), &candidate.with_open(false));
    let recorded = gate(&base, &candidate);
    let best = gate(&base.with_open(false), &candidate.with_open(true));
    let holds = [&worst, &recorded, &best].map(Gate::passes);
    let verdict = match holds {
        [true, true, true] => "PASS",
        [false, false, false] => "NO PASS",
        _ => "NOT DECIDED",
    };
    let mut warnings = remarks([(&base, "base"), (&candidate, "candidate")]);
    warnings.extend(worst.warnings);
    let mut out = recorded.numbers;
    out["verdict"] = verdict.into();
    // Of the worst case: what is left when nothing speaks for the candidate
    // but its measured attempts.
    out["rules"] = if verdict == "PASS" {
        worst.rules
    } else {
        vec![]
    }
    .into();
    out["models"] = models;
    out["warnings"] = warnings.into();
    out["notes"] = worst.notes.into();
    out["open"] = json!({ "base": base.open(), "candidate": candidate.open() });
    out["otherModels"] = json!({ "base": base.helpers(), "candidate": candidate.helpers() });
    out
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

/// The open attempts of both files, two lines per reason.
fn open_lines(open: &Value) -> Vec<String> {
    let line = |side: &str, group: &Value| {
        let places: Vec<&str> = group["where"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        format!(
            "  {side}, {} attempt(s): {}\n    {}",
            group["attempts"],
            group["why"].as_str().unwrap_or("?"),
            places.join(", ")
        )
    };
    let mut out = vec![];
    for side in ["base", "candidate"] {
        for group in open[side].as_array().into_iter().flatten() {
            out.push(line(side, group));
        }
    }
    out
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
    for n in list(&c["notes"]) {
        let _ = writeln!(out, "NOTE: {n}");
    }
    let open = open_lines(&c["open"]);
    if !open.is_empty() {
        let _ = writeln!(
            out,
            "Open attempts, which do not show what the model can do (the numbers above take them as recorded; the gate has to hold when those of the base passed and those of the candidate failed, and the other way round):\n{}",
            open.join("\n")
        );
    }
    let _ = write!(
        out,
        "Gate: {}",
        match c["verdict"].as_str() {
            Some("PASS") => format!("PASS ({})", list(&c["rules"]).join("; ")),
            Some("NOT DECIDED") =>
                "NOT DECIDED (it depends on the open attempts: repeat the runs that have them)"
                    .into(),
            _ => "NO PASS (no rule holds)".to_owned(),
        }
    );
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
        assert_eq!(better["notes"], json!([]));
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

    /// The attempts of a run, to change them.
    fn attempts(run: &mut Value) -> &mut Vec<Value> {
        run["suites"][0]["results"].as_array_mut().unwrap()
    }

    /// Attempt `i` as it is saved when the provider failed.
    fn fail_turn(run: &mut Value, i: usize) {
        let a = &mut attempts(run)[i];
        a["passed"] = false.into();
        a["metadata"] =
            json!({ "mode": "integration", "turnFailed": "I encountered an error: 503" });
        a.as_object_mut().unwrap().remove("usage");
    }

    fn said(c: &Value, place: &str, what: &str) -> bool {
        let lines = c[place].as_array().unwrap();
        lines.iter().any(|l| l.as_str().unwrap().contains(what))
    }

    #[test]
    fn missing_usage_is_not_zero() {
        let base = run("a", "333333", 10);
        let mut silent = run("b", "333333", 1);
        for r in attempts(&mut silent).iter_mut().take(3) {
            r.as_object_mut().unwrap().remove("usage");
        }
        let c = compare(&base, &silent);
        assert_eq!(c["verdict"], "NO PASS");
        assert_eq!(c["bothSolved"]["measures"]["toolCalls"]["tasks"], 5);
        assert_eq!(c["bothSolved"]["measures"]["latencyMs"]["tasks"], 6);
        assert!(said(&c, "notes", "reported for 5 of the 6 tasks"), "{c}");
        // Every task reports them, but too few attempts do.
        let mut few = run("b", "333333", 1);
        for (i, r) in attempts(&mut few).iter_mut().enumerate() {
            if [0, 3, 6, 9].contains(&i) {
                r.as_object_mut().unwrap().remove("usage");
            }
        }
        let c = compare(&base, &few);
        assert_eq!(c["verdict"], "NO PASS");
        assert!(said(&c, "notes", "only 14 of the 18 attempts"), "{c}");
    }

    #[test]
    fn a_provider_outage_never_makes_a_pass() {
        // The same results; ten of sixty base turns failed at the provider.
        let mut base = run("a", "33333333333333300000", 10);
        for i in 0..10 {
            fail_turn(&mut base, i);
        }
        let same = run("b", "33333333333333300000", 10);
        let c = compare(&base, &same);
        assert_eq!(c["verdict"], "NOT DECIDED");
        assert_eq!(c["rules"], json!([]));
        // One line for all of them.
        assert_eq!(
            c["open"]["base"],
            json!([{
                "why": "turn failed: I encountered an error: 503", "attempts": 10,
                "where": ["s/t00 #1 #2 #3", "s/t01 #1 #2 #3", "s/t02 #1 #2 #3", "s/t03 #1"],
            }])
        );
        let text = report(&c);
        assert!(
            text.contains(
                "  base, 10 attempt(s): turn failed: I encountered an error: 503\n    s/t00 #1 #2 #3, "
            ),
            "{text}"
        );
        assert!(text.contains("Gate: NOT DECIDED"), "{text}");
        // An outage of the candidate is no proof against it.
        let mut out = run("b", "33333333333333333300", 10);
        for i in 0..9 {
            fail_turn(&mut out, i);
        }
        let clean = run("a", "33333333333333300000", 10);
        assert_eq!(compare(&clean, &out)["verdict"], "NOT DECIDED");
        // One open attempt on each side does not hide a clear result.
        let (mut base, mut better) = (
            run("a", "33333333000000000000", 10),
            run("b", "33333333333333333000", 10),
        );
        fail_turn(&mut base, 59);
        fail_turn(&mut better, 0);
        assert_eq!(compare(&base, &better)["verdict"], "PASS");
        fail_turn(&mut base, 0);
        assert_eq!(compare(&base, &base.clone())["verdict"], "NOT COMPARABLE");
        let mut worse = run("b", "33333300000000000000", 10);
        fail_turn(&mut worse, 0);
        assert_eq!(compare(&base, &worse)["verdict"], "NO PASS");
    }

    #[test]
    fn a_near_miss_is_explained() {
        let check = |base: &str, candidate: &str, calls: u64, why: &str| {
            let c = compare(&run("a", base, 10), &run("b", candidate, calls));
            assert_eq!(c["verdict"], "NO PASS", "{why}");
            assert!(said(&c, "notes", why), "{why}: {}", c["notes"]);
            assert!(report(&c).contains("NOTE: "));
        };
        check(
            "33333333300000000000",
            "33333331111111111110",
            10,
            "fewer tasks are solved (9 -> 7)",
        );
        check(
            "33333333333333111111",
            "22222222222222222222",
            10,
            "8 attempt(s) fewer passed",
        );
        check(
            "33333333333333333333",
            "33333333333333333332",
            4,
            "1 attempt(s) fewer passed",
        );
        check("3333", "3333", 1, "only 4 task(s) are solved by both");
        // One task with very many calls carries the total.
        let (mut base, mut outlier) = (run("a", "33333333333", 5), run("b", "33333333333", 6));
        for r in attempts(&mut base).iter_mut().take(3) {
            r["usage"]["toolCalls"] = 300.into();
        }
        let c = compare(&base, &outlier);
        assert_eq!(c["verdict"], "NO PASS");
        assert!(said(&c, "notes", "in the median task is +20%"), "{c}");
        assert!(said(&c, "warnings", "+10 points are out of reach"));
        // Half of the tasks need far fewer calls, but the total does not fall.
        for r in attempts(&mut outlier).iter_mut().skip(3).take(18) {
            r["usage"]["toolCalls"] = 1.into();
        }
        for r in attempts(&mut outlier).iter_mut().take(3) {
            r["usage"]["toolCalls"] = 300.into();
        }
        assert!(said(
            &compare(&base, &outlier),
            "notes",
            "the change in total is"
        ));
        let small = compare(&run("a", "33333", 10), &run("b", "33333", 5));
        assert_eq!(small["verdict"], "PASS");
        assert!(said(&small, "warnings", "rests on 5 tasks only"));
    }

    #[test]
    fn helpers_and_cut_turns_are_named() {
        let with = |run: &mut Value, model: &str, n: usize| {
            for r in attempts(run).iter_mut().take(n) {
                r["usage"]["models"] = json!([model]);
            }
        };
        let (mut base, mut better) = (run("a", "000000", 10), run("b", "333333", 10));
        with(&mut base, "gpt-big", 1);
        with(&mut better, "gpt-big", 18);
        let c = compare(&base, &better);
        assert_eq!(c["verdict"], "PASS");
        assert_eq!(c["otherModels"]["candidate"], json!({ "gpt-big": 18 }));
        assert!(said(&c, "warnings", "candidate file: gpt-big in 18"), "{c}");
        // Only the candidate had this help: its passes are not its own.
        let c = compare(&run("a", "000000", 10), &better);
        assert_eq!(c["verdict"], "NOT DECIDED");
        let open = &c["open"]["candidate"][0];
        assert!(open["why"].as_str().unwrap().contains("gpt-big took part"));
        // The model under test of the other file is no stranger.
        with(&mut better, "A", 18);
        let c = compare(&run("a", "000000", 10), &better);
        assert_eq!(c["verdict"], "PASS");

        // Turns the harness ended show no model, and are failures all the same.
        let mut slow = run("b", "333330", 10);
        for (i, flag) in [(15, "timedOut"), (16, "askedUser")] {
            let a = &mut attempts(&mut slow)[i];
            a["metadata"] = json!({ "mode": "integration", flag: true });
            a.as_object_mut().unwrap().remove("usage");
        }
        attempts(&mut slow)[0]["metadata"]["failedTurns"] = json!(["503"]);
        // Neither does one that ended at a broken tool call.
        fail_turn(&mut slow, 17);
        attempts(&mut slow)[17]["metadata"] =
            json!({ "mode": "integration", "brokenCall": "malformed" });
        let c = compare(&run("a", "333330", 10), &slow);
        assert_eq!(
            (&c["verdict"], &c["open"]["candidate"]),
            (&json!("NO PASS"), &json!([]))
        );
        assert!(said(
            &c,
            "warnings",
            "2 attempt(s) in the candidate file were ended"
        ));
        assert!(said(
            &c,
            "warnings",
            "1 attempt(s) in the candidate file broke off at a tool call"
        ));
        assert!(said(
            &c,
            "warnings",
            "1 attempt(s) in the candidate file had to be repeated"
        ));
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
                        r["metadata"] = json!({ "mode": "integration", "modelConfirmed": false });
                    }
                }),
                "ignores --model",
            ),
            (
                edit(&|s| s["turnTimeoutSeconds"] = 60.into()),
                "different --turn-timeout",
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
        // Attempts of unknown origin count against the candidate.
        let unknown = |s: &mut Value, n: usize| {
            for r in s["results"].as_array_mut().unwrap().iter_mut().take(n) {
                r["metadata"] = json!({ "mode": "integration", "modelConfirmed": false });
            }
        };
        let some = edit(&|s| unknown(s, 1));
        let c = compare(&base, &some);
        assert_eq!(c["verdict"], "NO PASS");
        let open = &c["open"]["candidate"][0];
        assert_eq!(open["where"], json!(["s/t00 #1"]));
        assert!(open["why"].as_str().unwrap().contains("does not show"));
        let mut better = run("b", "333", 10);
        unknown(&mut better["suites"][0], 8);
        let c = compare(&run("a", "003", 10), &better);
        assert_eq!(c["verdict"], "NOT DECIDED");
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
