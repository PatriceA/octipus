//! `octipus eval …`: the eval harness CLI (src/eval/cli.ts) in unit mode,
//! plus `octipus eval decisions` (decisions-cli.ts). Same options and exit
//! codes: 0 every test passed, 1 a test failed or regressed (or bad usage),
//! 2 the run could not be set up. Ctrl-C cancels with 130 and saves nothing.

use std::path::Path;

use super::{decisions, suites};

/// Parsed options (`parseArgs`).
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Default, PartialEq)]
struct Opts {
    suite: Option<String>,
    tags: Vec<String>,
    model: Option<String>,
    grader: Option<String>,
    integration: bool,
    detailed: bool,
    json_only: bool,
    no_save: bool,
    eval_dir: Option<String>,
    baseline: Option<String>,
    repeat: Option<u32>,
    k: Option<u32>,
    gate: Option<String>,
    admit: bool,
    help: bool,
}

/// `count(flag, raw)`: a positive whole number, else Node's message.
fn count(flag: &str, raw: Option<&String>) -> Result<u32, String> {
    let text = raw.map_or("", String::as_str);
    text.trim()
        .parse::<u32>()
        .ok()
        .filter(|n| *n >= 1 && !text.trim().is_empty())
        .ok_or_else(|| format!("{flag} needs a positive whole number (got \"{text}\")"))
}

/// `parseArgs`: the options, or the message to print before exit 1.
fn parse_args(args: &[String]) -> Result<Opts, String> {
    let mut o = Opts::default();
    let mut i = 0;
    let next = |i: &mut usize| {
        *i += 1;
        args.get(*i).cloned()
    };
    while i < args.len() {
        match args[i].as_str() {
            "--suite" | "-s" => o.suite = next(&mut i),
            "--tag" | "-t" => o.tags.extend(next(&mut i)),
            "--model" | "-m" => o.model = next(&mut i),
            "--grader" | "-g" => o.grader = next(&mut i),
            // Unit tests run one at a time and call no backend: read, unused.
            "--concurrency" | "-c" | "--base-url" => drop(next(&mut i)),
            "--integration" | "-i" => o.integration = true,
            "--detailed" | "-d" => o.detailed = true,
            "--json" | "-j" => o.json_only = true,
            "--no-save" => o.no_save = true,
            "--eval-dir" => o.eval_dir = next(&mut i),
            "--baseline" => o.baseline = next(&mut i),
            "--repeat" | "-r" => o.repeat = Some(count("--repeat", next(&mut i).as_ref())?),
            "--k" => o.k = Some(count("--k", next(&mut i).as_ref())?),
            "--gate" => {
                o.gate = Some(match args.get(i + 1).filter(|a| !a.starts_with('-')) {
                    Some(p) => {
                        i += 1;
                        p.clone()
                    }
                    None => "default".into(),
                });
            }
            "--admit" => o.admit = true,
            "--help" | "-h" => o.help = true,
            arg if !arg.starts_with('-') => o.suite = Some(arg.to_owned()),
            arg => return Err(format!("Unknown option: {arg}")),
        }
        i += 1;
    }
    Ok(o)
}

const HELP: &str = "
Agent Evaluation Harness (native, unit mode)

Usage: octipus eval [options]
       octipus eval decisions [set...] [--write-baseline] [--json]

Options:
  --suite, -s <name>      Run a specific suite (matched by filename). A name
                          that is a decision set in eval/decisions/ runs that set.
  --tag, -t <tag>         Filter tests by tag (can be repeated)
  --model, -m <model>     Model for reply assertions (default: the database default)
  --grader, -g <model>    Model for LLM-graded assertions (default: --model)
  --concurrency, -c <n>   Accepted; unit tests run one at a time
  --integration, -i       Not available natively (needs live model turns)
  --detailed, -d          Show all assertion details (not just failures)
  --json, -j              Output JSON only (no console table)
  --no-save               Don't save results to eval/results/
  --eval-dir <path>       Custom eval directory (default: ./eval)
  --baseline <path>       Gate on regressions against a previous results file.
                          Pass \"latest\" for the newest file in eval/results/.
  --repeat, -r <n>        Attempts per test (default 1). Reports pass@1, pass@k
                          and pass^k per test.
  --k <n>                 k for pass@k / pass^k (default: --repeat)
  --admit, --gate [path]  Not available natively (they grade --integration runs)
  --help, -h              Show this help message

Unit mode classifies each input and asks the model for the reply when an
assertion reads it. Tests that need a route, tools, memories or end state are
reported as setup errors. The red-team suite is never run.
";

/// The CLI with Ctrl-C cancellation.
pub async fn main(args: Vec<String>, cwd: &Path, database_url: Option<&str>) -> i32 {
    tokio::select! {
        code = run(&args, cwd, database_url) => code,
        Ok(()) = tokio::signal::ctrl_c() => {
            eprintln!("Eval run cancelled");
            130
        }
    }
}

#[allow(clippy::too_many_lines)] // `main` of eval/runner.ts
async fn run(args: &[String], cwd: &Path, database_url: Option<&str>) -> i32 {
    match args.first().map(String::as_str) {
        Some("decisions") => return decisions::cli(&args[1..], cwd, database_url).await,
        Some(suites::RED_TEAM) => return refuse_red_team(),
        _ => {}
    }
    let o = match parse_args(args) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    if o.help {
        println!("{HELP}");
        return 0;
    }
    if o.suite.as_deref() == Some(suites::RED_TEAM) {
        return refuse_red_team();
    }
    if let Some(code) = unsupported(&o) {
        return code;
    }
    let dir = o
        .eval_dir
        .as_ref()
        .map_or_else(|| cwd.join("eval"), |d| cwd.join(d));
    if !o.json_only {
        print_header(&o, &dir);
    }
    let loaded = suites::load_suites(&dir, o.suite.as_deref());
    if loaded.is_empty() {
        // The legacy run's `suite` may name a decision set.
        if let Some(s) = &o.suite
            && dir.join("decisions").join(format!("{s}.yaml")).is_file()
        {
            let mut rest = vec![s.clone()];
            if o.json_only {
                rest.push("--json".into());
            }
            return decisions::cli(&rest, dir.parent().unwrap_or(cwd), database_url).await;
        }
        eprintln!("No eval suites found. Create .yaml files in the eval/ directory.");
        return 1;
    }
    if !o.json_only {
        let tests: usize = loaded
            .iter()
            .map(|s| s["tests"].as_array().map_or(0, Vec::len))
            .sum();
        println!("Found {} suite(s) with {tests} total tests", loaded.len());
        println!();
    }
    let repeat = o.repeat.unwrap_or(1);
    let k = o.k.unwrap_or(repeat);
    // The model registry and the vault need the database (Node inits both
    // in unit mode); only opened when a suite asks the model.
    let install = if loaded.iter().any(|s| suites::needs_model(s, &o.tags)) {
        let Some(url) = database_url else {
            eprintln!("Database init failed: DATABASE_URL is not set");
            return 2;
        };
        match suites::llm::Install::connect(url).await {
            Ok(i) => Some(i),
            Err(e) => {
                eprintln!("Database init failed: {e}");
                return 2;
            }
        }
    } else {
        None
    };
    let models = suites::Models {
        llm: install.as_ref().map(|i| i as &dyn suites::llm::Llm),
        model: o.model.as_deref(),
        grader: o.grader.as_deref(),
    };
    let mut results = vec![];
    for s in &loaded {
        match suites::run_suite(s, &o.tags, repeat, k, models).await {
            Ok(r) => results.push(r),
            Err(e) => {
                eprintln!("Eval runner failed: Error: {e}");
                return 2;
            }
        }
        // Let a Ctrl-C between suites through.
        tokio::task::yield_now().await;
    }
    let report = suites::to_json(&results);
    if o.json_only {
        println!(
            "{}",
            serde_json::to_string_pretty(&report).unwrap_or_default()
        );
    } else {
        println!("{}", suites::report_console(&results, o.detailed));
    }
    let results_dir = dir.join("results");
    if !o.no_save {
        match suites::save(&report, &results_dir) {
            Ok(p) if !o.json_only => println!("Results saved to {}", p.display()),
            Ok(_) => {}
            Err(e) => {
                eprintln!("Eval runner failed: could not save results: {e}");
                return 2;
            }
        }
    }
    let regressed = match &o.baseline {
        Some(b) => match baseline_gate(b, &results_dir, &report, o.json_only) {
            Ok(r) => r,
            Err(code) => return code,
        },
        None => false,
    };
    let any_failed = results
        .iter()
        .any(|r| r["failed"].as_u64().unwrap_or(0) > 0)
        || regressed;
    i32::from(any_failed)
}

/// Options this runner refuses (exit 2): they need live model turns.
fn unsupported(o: &Opts) -> Option<i32> {
    if o.integration {
        eprintln!(
            "--integration is not available in the native eval runner: it drives live agent turns through a running backend."
        );
        return Some(2);
    }
    if o.gate.is_some() || o.admit {
        eprintln!(
            "--gate and --admit are not available in the native eval runner: the gate grades --integration runs, which this runner does not make."
        );
        return Some(2);
    }
    None
}

/// The run's opening lines.
fn print_header(o: &Opts, dir: &Path) {
    println!("Loading eval suites from {}...", dir.display());
    if let Some(s) = &o.suite {
        println!("  Filtering suite: {s}");
    }
    if !o.tags.is_empty() {
        println!("  Filtering tags: {}", o.tags.join(", "));
    }
    if let Some(m) = &o.model {
        println!("  Model override: {m}");
    }
    println!("  Mode: unit (direct classifier import)");
    println!();
}

/// `--baseline`: whether a test that passed in the baseline fails now, or
/// the exit code when there is no readable baseline.
fn baseline_gate(
    b: &str,
    results_dir: &Path,
    report: &serde_json::Value,
    json_only: bool,
) -> Result<bool, i32> {
    let Some(path) = suites::resolve_baseline(b, results_dir) else {
        eprintln!("No baseline found ({b}). Run once without --baseline to create one.");
        return Err(2);
    };
    let base = std::fs::read_to_string(&path)
        .map_err(|e| e.to_string())
        .and_then(|t| serde_json::from_str(&t).map_err(|e| e.to_string()))
        .map_err(|e| {
            eprintln!("Eval runner failed: {}: {e}", path.display());
            2
        })?;
    let (regressed, text) = suites::compare_to_baseline(&base, report);
    if !json_only {
        println!("\nBaseline: {}", path.display());
        println!("{text}");
    }
    Ok(regressed)
}

fn refuse_red_team() -> i32 {
    eprintln!(
        "The red-team suite is not run by the native eval runner: it reproduces only defensive, model-free evaluations."
    );
    2
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn options_parse_like_cli_ts() {
        let o = parse_args(&args(&[
            "routing",
            "-t",
            "a",
            "--tag",
            "b",
            "-m",
            "m1",
            "-r",
            "3",
            "--gate",
            "--no-save",
        ]))
        .unwrap();
        assert_eq!(o.suite.as_deref(), Some("routing"));
        assert_eq!(o.tags, ["a", "b"]);
        assert_eq!(
            (o.repeat, o.gate.as_deref(), o.no_save),
            (Some(3), Some("default"), true)
        );
        assert_eq!(
            parse_args(&args(&["--gate", "g.json"]))
                .unwrap()
                .gate
                .as_deref(),
            Some("g.json")
        );
        assert_eq!(
            parse_args(&args(&["--bogus"])).unwrap_err(),
            "Unknown option: --bogus"
        );
        assert_eq!(
            parse_args(&args(&["--repeat", "0"])).unwrap_err(),
            "--repeat needs a positive whole number (got \"0\")"
        );
        assert_eq!(
            parse_args(&args(&["--k"])).unwrap_err(),
            "--k needs a positive whole number (got \"\")"
        );
    }

    #[tokio::test]
    async fn exit_codes_are_honest() {
        let tmp = std::env::temp_dir().join(format!("octipus-eval-cli-{}", uuid::Uuid::new_v4()));
        let eval = tmp.join("eval");
        std::fs::create_dir_all(&eval).unwrap();
        std::fs::write(
            eval.join("ok.yaml"),
            "name: ok\ntests:\n  - id: hi\n    input: hi\n    assertions:\n      - type: latency_under\n        value: 60000\n",
        )
        .unwrap();
        std::fs::write(
            eval.join("bad.yaml"),
            "name: bad\ntests:\n  - id: r\n    input: hi\n    assertions:\n      - type: routes_to_role\n        value: coder\n",
        )
        .unwrap();
        let run = |a: &[&str]| main(args(a), &tmp, None);
        assert_eq!(run(&["ok"]).await, 0);
        let saved: Vec<_> = std::fs::read_dir(eval.join("results")).unwrap().collect();
        assert_eq!(saved.len(), 1);
        assert_eq!(run(&["bad", "--no-save"]).await, 1);
        assert_eq!(run(&["missing", "--no-save"]).await, 1);
        assert_eq!(run(&["-i"]).await, 2);
        assert_eq!(run(&["--admit"]).await, 2);
        assert_eq!(run(&["red-team"]).await, 2);
        assert_eq!(run(&["--suite", "red-team"]).await, 2);
        assert_eq!(
            run(&["ok", "--no-save", "--baseline", "nope.json"]).await,
            2
        );
        assert_eq!(run(&["ok", "--no-save", "--baseline", "latest"]).await, 0);
        assert_eq!(run(&["decisions", "--nope"]).await, 1);
        assert_eq!(run(&["decisions"]).await, 1, "no eval/decisions dir");
        std::fs::create_dir_all(eval.join("decisions")).unwrap();
        std::fs::write(eval.join("decisions/s.yaml"), "name: s\ncases: []\n").unwrap();
        assert_eq!(run(&["decisions"]).await, 2, "no database");
        assert_eq!(
            run(&["--suite", "s"]).await,
            2,
            "suite falls through to the decision set"
        );
        std::fs::remove_dir_all(&tmp).unwrap();
    }
}
