//! `octipus eval …`: the eval harness CLI (src/eval/cli.ts) in unit mode,
//! plus `octipus eval decisions` (decisions-cli.ts) and `octipus eval
//! compare`. Same options and exit
//! codes: 0 every test passed, 1 a test failed or regressed (or bad usage),
//! 2 the run could not be set up. Ctrl-C cancels with 130; an integration run
//! keeps what it had in `eval/results/partial-<time>.json`.

use std::path::Path;
use std::time::Duration;

use super::{compare, decisions, gate, suites, workspace};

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
    base_url: Option<String>,
    workspace_dir: Option<String>,
    keep_workspaces: Option<String>,
    turn_timeout: Option<u32>,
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
            // Tests run one at a time: read, unused.
            "--concurrency" | "-c" => drop(next(&mut i)),
            "--base-url" => o.base_url = next(&mut i),
            "--workspace-dir" => o.workspace_dir = next(&mut i),
            "--keep-workspaces" => o.keep_workspaces = next(&mut i),
            "--turn-timeout" => {
                o.turn_timeout = Some(count("--turn-timeout", next(&mut i).as_ref())?);
            }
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
    if o.workspace_dir.is_some() && !o.integration {
        return Err("--workspace-dir needs --integration".into());
    }
    Ok(o)
}

const HELP: &str = "
Agent Evaluation Harness (native)

Usage: octipus eval [options]
       octipus eval decisions [set...] [--write-baseline] [--json]
       octipus eval compare <base.json> <candidate.json> [--json]

Options:
  --suite, -s <name>      Run a specific suite (matched by filename). A name
                          that is a decision set in eval/decisions/ runs that set.
  --tag, -t <tag>         Filter tests by tag (can be repeated)
  --model, -m <model>     Model for reply assertions (default: the database default)
  --grader, -g <model>    Model for LLM-graded assertions (default: --model)
  --concurrency, -c <n>   Accepted; tests run one at a time
  --integration, -i       Run each turn through a running backend's /api/chat
                          (token: OCTIPUS_API_KEY or ~/.octipus/mcp-token)
  --base-url <url>        Backend for --integration (default http://localhost:3005)
  --workspace-dir <path>  The folder on this host that the backend's agent works
                          in, for tests that change files. Each attempt gets a
                          fresh copy of its repository there. The commands that
                          judge the work run on this host, not in a sandbox.
  --keep-workspaces <dir> Keep the agent's copies in this folder
  --turn-timeout <s>      Longest time of a turn in such a test (default 1800)
  --detailed, -d          Show all assertion details (not just failures)
  --json, -j              Output JSON only (no console table)
  --no-save               Don't save results to eval/results/. Otherwise a run
                          with --integration that is cut off leaves the finished
                          tests there as partial-<time>.json.
  --eval-dir <path>       Custom eval directory (default: ./eval)
  --baseline <path>       Gate on regressions against a previous results file.
                          Pass \"latest\" for the newest file in eval/results/.
  --repeat, -r <n>        Attempts per test (default 1). Reports pass@1, pass@k
                          and pass^k per test.
  --k <n>                 k for pass@k / pass^k (default: --repeat)
  --admit                 Update the gate file from this run: a test that passed
                          every attempt of a run of 5 or more is admitted with
                          its fingerprint; a test with a failed attempt is removed.
  --gate [path]           GO / NO-GO against the admitted tests (default
                          <eval-dir>/gate.json). Exit 0 only on GO.
  --help, -h              Show this help message

Unit mode classifies each input and asks the model for the reply when an
assertion reads it. Tests that need a route, tools, memories or end state are
reported as setup errors there; --integration observes routes and tools, and
reports memory and end-state fixtures as setup errors. The red-team suite is
never run.
";

/// The CLI with Ctrl-C cancellation.
pub async fn main(args: Vec<String>, cwd: &Path, database_url: Option<&str>) -> i32 {
    let token = api_token();
    tokio::select! {
        code = run(&args, cwd, database_url, &token) => code,
        Ok(()) = tokio::signal::ctrl_c() => {
            eprintln!("Eval run cancelled");
            130
        }
    }
}

#[allow(clippy::too_many_lines)] // `main` of eval/runner.ts
pub(super) async fn run(
    args: &[String],
    cwd: &Path,
    database_url: Option<&str>,
    token: &str,
) -> i32 {
    match args.first().map(String::as_str) {
        Some("decisions") => return decisions::cli(&args[1..], cwd, database_url).await,
        Some("compare") => return compare::cli(&args[1..], cwd),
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
    let dir = o
        .eval_dir
        .as_ref()
        .map_or_else(|| cwd.join("eval"), |d| cwd.join(d));
    let integration = if o.integration {
        match integration_of(&o, cwd, &dir, token).await {
            Ok(i) => Some(i),
            Err(e) => {
                eprintln!("Eval runner failed: {e}");
                return 2;
            }
        }
    } else {
        None
    };
    if !o.json_only {
        print_header(&o, &dir);
    }
    let mut loaded = suites::load_suites(&dir, o.suite.as_deref());
    // A plain run of everything stays what it was: these suites could only
    // report setup errors without a workspace.
    if o.suite.is_none() && o.tags.is_empty() && o.workspace_dir.is_none() {
        loaded.retain(|s| {
            let skip = suites::only_workspaces(s);
            if skip {
                eprintln!(
                    "Skipping suite {}: it needs --integration and --workspace-dir.",
                    s["name"].as_str().unwrap_or_default()
                );
            }
            !skip
        });
    }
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
    let wants_model = |s: &serde_json::Value| {
        if o.integration {
            suites::needs_grader(s, &o.tags)
        } else {
            suites::needs_model(s, &o.tags)
        }
    };
    let install = if loaded.iter().any(wants_model) {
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
        integration: integration.as_ref(),
        llm: install.as_ref().map(|i| i as &dyn suites::llm::Llm),
        model: o.model.as_deref(),
        grader: o.grader.as_deref(),
    };
    let results_dir = dir.join("results");
    let partial = results_dir.join(format!("partial-{}.json", suites::file_time()));
    if o.integration && !o.no_save {
        eprintln!(
            "Until the run ends, finished tests are kept in {}",
            partial.display()
        );
    }
    let mut results = vec![];
    for s in &loaded {
        // What `eval compare` needs to know that two runs match.
        let prints = gate::fingerprints(s, &dir);
        let complete = |mut r: serde_json::Value| {
            r["fingerprints"] = prints.clone();
            if o.workspace_dir.is_some() {
                r["turnTimeoutSeconds"] = turn_timeout(&o).into();
            }
            r
        };
        let keep = |so_far: serde_json::Value| {
            if o.no_save {
                return;
            }
            let mut all = results.clone();
            all.push(complete(so_far));
            if let Err(e) = suites::save_as(&suites::to_json(&all), &partial) {
                eprintln!("Could not save the results so far: {e}");
            }
        };
        match suites::run_suite(s, &o.tags, repeat, k, models, &keep).await {
            Ok(r) => {
                let r = complete(r);
                results.push(r);
            }
            Err(e) => {
                eprintln!("Eval runner failed: Error: {e}");
                return 2;
            }
        }
        // Let a Ctrl-C between suites through.
        tokio::task::yield_now().await;
    }
    if let Some(w) = unconfirmed(&results) {
        eprintln!("{w}");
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
    if !o.no_save {
        match suites::save(&report, &results_dir) {
            Ok(p) => {
                let _ = std::fs::remove_file(&partial);
                if !o.json_only {
                    println!("Results saved to {}", p.display());
                }
            }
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
    if o.gate.is_some() || o.admit {
        return match gate_and_admit(&o, &dir, &loaded, &results, regressed) {
            Ok(Some(code)) => code,
            Ok(None) => i32::from(any_failed(&results, regressed)),
            Err(e) => {
                eprintln!("Eval runner failed: {e}");
                2
            }
        };
    }
    i32::from(any_failed(&results, regressed))
}

fn any_failed(results: &[serde_json::Value], regressed: bool) -> bool {
    results
        .iter()
        .any(|r| r["failed"].as_u64().unwrap_or(0) > 0)
        || regressed
}

/// The warning about replies that do not show which model gave them.
fn unconfirmed(results: &[serde_json::Value]) -> Option<String> {
    let asked: Vec<bool> = results
        .iter()
        .flat_map(|s| s["results"].as_array().into_iter().flatten())
        .filter_map(|r| r["metadata"]["modelConfirmed"].as_bool())
        .collect();
    let open = asked.iter().filter(|c| !**c).count();
    (open > 0).then(|| {
        format!(
            "WARNING: {open} of {} replies do not show which model answered: a CLI agent took part, the provider counts no tokens, or the backend is older than --model and ignored it. If it is all of them, these results are no measurement of the model.",
            asked.len()
        )
    })
}

/// The longest time of a workspace turn, in seconds.
fn turn_timeout(o: &Opts) -> u32 {
    o.turn_timeout.unwrap_or(1800)
}

/// `getApiToken`; empty when there is none.
fn api_token() -> String {
    let from_env = std::env::var("OCTIPUS_API_KEY").unwrap_or_default();
    if from_env.trim().is_empty() {
        std::env::var_os("HOME")
            .map(|h| Path::new(&h).join(".octipus").join("mcp-token"))
            .and_then(|p| std::fs::read_to_string(p).ok())
            .map(|t| t.trim().to_owned())
            .unwrap_or_default()
    } else {
        from_env.trim().to_owned()
    }
}

/// The backend of `--integration` and the folder of `--workspace-dir`.
async fn integration_of(
    o: &Opts,
    cwd: &Path,
    dir: &Path,
    token: &str,
) -> Result<suites::Integration, String> {
    if token.is_empty() {
        return Err("Integration mode needs an api token: set OCTIPUS_API_KEY, or start the backend so it mints ~/.octipus/mcp-token.".into());
    }
    let mut backend = suites::Integration {
        base_url: o
            .base_url
            .clone()
            .unwrap_or_else(|| "http://localhost:3005".into()),
        token: token.to_owned(),
        http: reqwest::Client::new(),
        workspaces: None,
    };
    if let Some(w) = &o.workspace_dir {
        let options = workspace::Options {
            workspace_dir: cwd.join(w),
            keep: o.keep_workspaces.as_ref().map(|k| cwd.join(k)),
            turn_timeout: Duration::from_secs(turn_timeout(o).into()),
        };
        backend.workspaces = Some(workspace::Workspaces::open(&backend, dir, options).await?);
    }
    Ok(backend)
}

/// `--gate` verdict against the file as it was before this run, then
/// `--admit`. `Some(code)` when the gate decides the exit code.
fn gate_and_admit(
    o: &Opts,
    dir: &Path,
    suites: &[serde_json::Value],
    results: &[serde_json::Value],
    regressed: bool,
) -> Result<Option<i32>, String> {
    let path = match o.gate.as_deref() {
        Some(p) if p != "default" => std::path::absolute(p).map_err(|e| e.to_string())?,
        _ => dir.join("gate.json"),
    };
    let before = gate::read(&path)?;
    let verdict = o
        .gate
        .as_ref()
        .map(|_| gate::decide(&before, suites, results, dir, o.suite.as_deref(), &o.tags));
    if let Some(v) = &verdict
        && !o.json_only
    {
        println!("{}", gate::report(v));
    }
    if o.admit {
        let today = chrono::Utc::now().format("%Y-%m-%d").to_string();
        let (members, change) = gate::admit(&before, suites, results, dir, &today);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        std::fs::write(&path, gate::serialize(&members)).map_err(|e| e.to_string())?;
        if !o.json_only {
            let list = |v: &[String]| {
                if v.is_empty() {
                    "none".to_owned()
                } else {
                    v.join(", ")
                }
            };
            println!("\nGate file: {}", path.display());
            println!("  admitted: {}", list(&change.admitted));
            println!("  removed: {}", list(&change.removed));
            if !change.unproven.is_empty() {
                println!(
                    "  passed but fewer than {} attempts (not admitted): {}",
                    gate::ADMISSION_ATTEMPTS,
                    change.unproven.join(", ")
                );
            }
        }
    }
    Ok(verdict.map(|v| i32::from(v.outcome != "GO" || regressed)))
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
    if o.integration {
        println!(
            "  Mode: integration ({})",
            o.base_url.as_deref().unwrap_or("http://localhost:3005")
        );
    } else {
        println!("  Mode: unit (direct classifier import)");
    }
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
        // `--admit` from a single passing attempt proves nothing yet.
        assert_eq!(run(&["ok", "--no-save", "--admit"]).await, 0);
        assert_eq!(
            std::fs::read_to_string(eval.join("gate.json")).unwrap(),
            "{}\n"
        );
        assert_eq!(
            run(&["ok", "--no-save", "--gate"]).await,
            1,
            "no admitted test ran: INCONCLUSIVE is not GO"
        );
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
