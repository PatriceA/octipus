//! Process-boundary checks independent of the transcribed Node parity peer.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::time::Duration;

use octipus_tools::cli_agent::codex_app::CodexLaunch;
use octipus_tools::cli_agent::{
    BuildEnv, BuildRequest, BuiltCommand, CliConnection, CliOutputParser, CliSettings, McpLaunch,
    NamedServer, RunResult, RunSpec, build, run_cli,
};

fn spec(root: &std::path::Path, script: &str) -> RunSpec {
    RunSpec {
        adapter: "Claude Code".into(),
        display_name: "QA fake CLI".into(),
        built: BuiltCommand {
            binary: "/bin/sh".into(),
            args: vec!["-c".into(), script.into()],
            stdin_prompt: None,
            keep_stdin_open: false,
            env: vec![],
            cwd: None,
            cleanup_paths: vec![],
            muse_turn: None,
            codex_app: None,
            acp: None,
        },
        base_env: vec![("PATH".into(), "/usr/bin:/bin".into())],
        workspace_cwd: root.into(),
        octipus_tools_only: false,
        expected_conversation: None,
        timeout: Some(Duration::from_millis(100)),
        active: None,
        mask: Vec::new(),
        buffer_output: false,
    }
}

#[tokio::test]
async fn timeout_still_applies_after_both_output_pipes_close() {
    let root = tempfile::tempdir().unwrap();
    let spec = spec(root.path(), "exec 1>&- 2>&-; exec sleep 600");
    let mut parser = CliOutputParser::new(root.path());
    let outcome = tokio::time::timeout(
        Duration::from_secs(3),
        run_cli(&spec, &mut parser, None, |_| {}),
    )
    .await
    .expect("configured timeout must cover process lifetime, even after pipe EOF")
    .unwrap();
    assert!(matches!(outcome.result, RunResult::Stopped { .. }));
    assert_eq!(outcome.signal.as_deref(), Some("SIGTERM"));
}

/// Keep failed regressions from leaving this test's private process group alive.
struct GroupCleanup(std::path::PathBuf);

impl Drop for GroupCleanup {
    fn drop(&mut self) {
        if let Ok(pid) = std::fs::read_to_string(&self.0)
            && let Ok(pid) = pid.trim().parse::<i32>()
            && let Some(pid) = rustix::process::Pid::from_raw(pid)
        {
            let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
        }
    }
}

#[tokio::test]
async fn timeout_terminates_descendants_holding_output_pipes() {
    let root = tempfile::tempdir().unwrap();
    let _cleanup = GroupCleanup(root.path().join("group-pid"));
    let mut spec = spec(root.path(), "echo $$ > group-pid; sleep 600 & wait");
    spec.timeout = Some(Duration::from_secs(1));
    let mut parser = CliOutputParser::new(root.path());
    let outcome = tokio::time::timeout(
        Duration::from_secs(4),
        run_cli(&spec, &mut parser, None, |_| {}),
    )
    .await
    .expect("descendant inherited pipes must close when the run is stopped")
    .unwrap();
    assert!(root.path().join("group-pid").exists());
    assert!(matches!(outcome.result, RunResult::Stopped { .. }));
    assert_eq!(outcome.signal.as_deref(), Some("SIGTERM"));
}

#[tokio::test]
async fn timeout_escalates_when_cli_ignores_sigterm() {
    let root = tempfile::tempdir().unwrap();
    let _cleanup = GroupCleanup(root.path().join("group-pid"));
    let mut spec = spec(
        root.path(),
        "trap '' TERM; echo $$ > group-pid; exec sleep 600",
    );
    spec.timeout = Some(Duration::from_secs(1));
    let mut parser = CliOutputParser::new(root.path());
    let outcome = tokio::time::timeout(
        Duration::from_secs(9),
        run_cli(&spec, &mut parser, None, |_| {}),
    )
    .await
    .expect("SIGKILL must end a CLI that ignores SIGTERM")
    .unwrap();
    assert!(root.path().join("group-pid").exists());
    assert!(matches!(outcome.result, RunResult::Stopped { .. }));
    assert_eq!(outcome.signal.as_deref(), Some("SIGKILL"));
}

#[tokio::test]
async fn missing_permission_handler_fails_closed() {
    let root = tempfile::tempdir().unwrap();
    let mut spec = spec(
        root.path(),
        r#"printf '%s\n' '{"type":"control_request","request_id":"qa-request","request":{"subtype":"can_use_tool","tool_name":"Bash","input":{}}}'; exec sleep 600"#,
    );
    spec.timeout = None;
    spec.built.keep_stdin_open = true;
    let mut parser = CliOutputParser::new(root.path());
    let outcome = tokio::time::timeout(
        Duration::from_secs(3),
        run_cli(&spec, &mut parser, None, |_| {}),
    )
    .await
    .expect("missing approval handler must stop instead of waiting forever")
    .unwrap();
    let RunResult::Stopped { reason, .. } = outcome.result else {
        panic!("unhandled permission request must stop the CLI");
    };
    assert_eq!(
        reason,
        "CLI permission protocol failed: no permission handler"
    );
}

#[tokio::test]
async fn no_output_success_is_explicit_and_cleans_runtime_paths() {
    let root = tempfile::tempdir().unwrap();
    let runtime = root.path().join("isolated-runtime");
    std::fs::create_dir(&runtime).unwrap();
    let mut spec = spec(root.path(), "exit 0");
    spec.timeout = None;
    spec.built.cleanup_paths.push(runtime.clone());
    let mut parser = CliOutputParser::new(root.path());
    let outcome = run_cli(&spec, &mut parser, None, |_| {}).await.unwrap();
    assert_eq!(outcome.result, RunResult::Completed("(no response)".into()));
    assert_eq!(outcome.exit_code, Some(0));
    assert!(!runtime.exists());
}

#[tokio::test]
async fn missing_executable_returns_start_error() {
    let root = tempfile::tempdir().unwrap();
    let mut spec = spec(root.path(), "");
    spec.built.binary = root.path().join("missing-cli").display().to_string();
    let mut parser = CliOutputParser::new(root.path());
    let error = run_cli(&spec, &mut parser, None, |_| {}).await.unwrap_err();
    assert!(error.starts_with("Cannot start "), "{error}");
    assert!(error.contains("missing-cli"), "{error}");
}

#[tokio::test]
async fn trailing_json_without_newline_is_not_lost() {
    let root = tempfile::tempdir().unwrap();
    let spec = spec(
        root.path(),
        r#"printf '%s' '{"type":"result","subtype":"success","result":"EOF answer"}'"#,
    );
    let mut parser = CliOutputParser::new(root.path());
    let outcome = run_cli(&spec, &mut parser, None, |_| {}).await.unwrap();
    assert_eq!(outcome.result, RunResult::Completed("EOF answer".into()));
}

#[tokio::test]
async fn stderr_tail_and_failure_diagnostic_have_separate_bounds() {
    let root = tempfile::tempdir().unwrap();
    let mut spec = spec(
        root.path(),
        "printf 'old-prefix' >&2; head -c 9000 /dev/zero | tr '\\000' x >&2; printf 'END' >&2; exit 7",
    );
    spec.timeout = None;
    let mut parser = CliOutputParser::new(root.path());
    let outcome = run_cli(&spec, &mut parser, None, |_| {}).await.unwrap();
    assert_eq!(outcome.stderr.len(), 8192);
    assert_eq!(outcome.stderr, format!("{}END", "x".repeat(8189)));
    let RunResult::Failed(message) = outcome.result else {
        panic!("nonzero exit must fail");
    };
    assert_eq!(
        message,
        format!("CLI /bin/sh exited with code 7: {}END", "x".repeat(997))
    );
}

#[test]
fn benchmark_stream_parser_preserves_every_answer() {
    let root = tempfile::tempdir().unwrap();
    let mut parser = CliOutputParser::new(root.path());
    let event = serde_json::json!({
        "type": "item.completed",
        "item": { "id": "benchmark-message", "type": "agent_message", "text": "answer" }
    });
    let started = std::time::Instant::now();
    for _ in 0..10_000 {
        let answer = parser
            .parse(std::hint::black_box(&event), "Codex CLI")
            .expect("completed message returns text");
        assert_eq!(answer.text, "answer");
        let _ = parser.drain_signals();
    }
    eprintln!(
        "CLI parser: 10000 completed messages in {:?}",
        started.elapsed()
    );
}

fn native_launch(root: &std::path::Path, adapter: &str) -> (BuiltCommand, String) {
    launch_with(root, adapter, &|_| None)
}

fn launch_with(
    root: &std::path::Path,
    adapter: &str,
    var: &dyn Fn(&str) -> Option<String>,
) -> (BuiltCommand, String) {
    let settings = CliSettings {
        extra_args: (adapter == "Codex CLI")
            .then(|| vec!["--strict-config".into(), "--color=never".into()]),
        ..CliSettings::default()
    };
    let (built, command) = launch(root, adapter, &settings, var);
    (built.unwrap(), command)
}

fn launch(
    root: &std::path::Path,
    adapter: &str,
    settings: &CliSettings,
    var: &dyn Fn(&str) -> Option<String>,
) -> (Result<BuiltCommand, String>, String) {
    launch_for_version(root, adapter, settings, var, None)
}

fn launch_for_version(
    root: &std::path::Path,
    adapter: &str,
    settings: &CliSettings,
    var: &dyn Fn(&str) -> Option<String>,
    antigravity_version: Option<&str>,
) -> (Result<BuiltCommand, String>, String) {
    let command = root.join("native bridge/octipus-mcp").display().to_string();
    let env = BuildEnv {
        tmp_dir: root.join("tmp"),
        home: root.join("home"),
        mcp: McpLaunch {
            command: command.clone(),
            args: vec![],
        },
        shell_guard_hook: Some("octipus cli-shell-guard".into()),
        var,
    };
    std::fs::create_dir_all(&env.home).unwrap();
    let connection = CliConnection {
        url: "http://127.0.0.1:1".into(),
        working_directory: Some(root.display().to_string()),
        codex_mcp_servers: Some(vec![NamedServer {
            name: "host tools".into(),
        }]),
        shell_guard: true,
        antigravity_version: antigravity_version.map(str::to_owned),
        ..CliConnection::default()
    };
    let built = build(
        &env,
        BuildRequest {
            tool_name: adapter,
            prompt: "QA launch config".into(),
            settings,
            system_messages: &[],
            system_prompt: None,
            agent_id: Some("qa-native"),
            connection: Some(&connection),
            max_token_budget: None,
            resume: None,
        },
    );
    (built, command)
}

/// Antigravity's three sign-ins, over both transports: its own login, a Gemini
/// API key, and Google Cloud credentials, which the private HOME would hide.
#[test]
fn antigravity_starts_with_the_chosen_sign_in() {
    let root = tempfile::tempdir().unwrap();
    let gcloud = root.path().join("home/.config/gcloud");
    std::fs::create_dir_all(&gcloud).unwrap();
    let file = gcloud.join("application_default_credentials.json");
    let get =
        |b: &BuiltCommand, k: &str| b.env.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
    let provider = |b: &BuiltCommand| {
        let raw = std::fs::read(b.cleanup_paths[0].join("settings.json")).unwrap();
        serde_json::from_slice::<serde_json::Value>(&raw).unwrap()["modelProvider"].clone()
    };
    let settings = |key: bool, cloud: bool| CliSettings {
        inherit_api_keys: Some(key),
        sign_in: cloud.then(|| "google-cloud".to_owned()),
        ..CliSettings::default()
    };
    for transport in ["", "acp"] {
        let run = |s: &CliSettings, project: Option<&str>| {
            let var = |k: &str| match k {
                "OCTIPUS_ANTIGRAVITY_TRANSPORT" => Some(transport.to_owned()),
                "GOOGLE_CLOUD_PROJECT" => project.map(str::to_owned),
                "GOOGLE_CLOUD_LOCATION" => Some("eu".to_owned()),
                _ => None,
            };
            launch(root.path(), "Antigravity", s, &var).0
        };
        let method = |b: &BuiltCommand| b.acp.as_ref().and_then(|a| a.auth_method);

        std::fs::write(&file, r#"{"type":"authorized_user"}"#).unwrap();
        let login = run(&settings(false, false), Some("p")).unwrap();
        assert_eq!((provider(&login), method(&login)), ("".into(), None));
        assert_eq!(get(&login, "AGY_ADC_AUTH"), None);

        let key = run(&settings(true, false), Some("p")).unwrap();
        assert_eq!(provider(&key), "gemini");
        assert_eq!(
            method(&key),
            (transport == "acp").then_some("gemini-api-key")
        );

        // Cloud credentials win over the older API key switch.
        let cloud = run(&settings(true, true), Some("p")).unwrap();
        assert_eq!((provider(&cloud), method(&cloud)), ("".into(), None));
        for (k, v) in [
            ("AGY_ADC_AUTH", "true"),
            ("GOOGLE_APPLICATION_CREDENTIALS", file.to_str().unwrap()),
            ("GOOGLE_CLOUD_QUOTA_PROJECT", "p"),
            ("GOOGLE_CLOUD_LOCATION", "eu"),
        ] {
            assert_eq!(get(&cloud, k).as_deref(), Some(v), "{k}");
        }

        // Without a project the CLI would use the service for personal accounts.
        let Err(e) = run(&settings(false, true), None) else {
            panic!("started without a project");
        };
        assert!(e.contains("GOOGLE_CLOUD_PROJECT"), "{e}");
        std::fs::write(&file, r#"{"quota_project_id":"own"}"#).unwrap();
        assert!(run(&settings(false, true), None).is_ok());
        // On a Google Cloud machine there is no file: the metadata server answers.
        std::fs::remove_file(&file).unwrap();
        let vm = run(&settings(false, true), None).unwrap();
        assert_eq!(get(&vm, "GOOGLE_APPLICATION_CREDENTIALS"), None);
    }
}

#[test]
fn claude_bridge_config_launches_native_mcp_without_node_arguments() {
    use std::os::unix::fs::PermissionsExt as _;
    let root = tempfile::tempdir().unwrap();
    let (built, command) = native_launch(root.path(), "Claude Code");
    let index = built.args.iter().position(|a| a == "--mcp-config").unwrap();
    let path = &built.args[index + 1];
    let config: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    assert_eq!(config["mcpServers"]["octipus"]["command"], command);
    assert_eq!(
        config["mcpServers"]["octipus"]["args"],
        serde_json::json!([])
    );
    assert_eq!(
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777,
        0o600
    );
}

#[test]
fn codex_bridge_config_quotes_native_mcp_path_with_spaces() {
    let root = tempfile::tempdir().unwrap();
    let exec = |k: &str| (k == "OCTIPUS_CODEX_TRANSPORT").then(|| "exec".to_owned());
    let (built, command) = launch_with(root.path(), "Codex CLI", &exec);
    let config = built
        .args
        .iter()
        .find(|a| a.contains("tool_timeout_sec"))
        .unwrap();
    assert!(config.contains(&format!(
        "command = {}",
        serde_json::to_string(&command).unwrap()
    )));
    assert!(config.contains("args = []"));
    assert!(config.contains("env_vars = [\"OCTIPUS_AGENT_URL\", \"OCTIPUS_AGENT_KEY\"]"));
}

/// Over the app-server the same settings go into the thread. The guard hook
/// needs `bypass_hook_trust` there: without it Codex skips the hook silently.
#[test]
fn codex_app_server_launch_carries_the_scope_into_the_thread() {
    let root = tempfile::tempdir().unwrap();
    let (built, command) = native_launch(root.path(), "Codex CLI");
    assert_eq!(built.args, ["app-server", "--strict-config"]);
    let launch = built.codex_app.unwrap();
    assert_eq!(launch.thread["approvalPolicy"], "on-request");
    assert_eq!(launch.thread["ephemeral"], true);
    assert_eq!(launch.input[0]["text"], "QA launch config");
    let config = &launch.thread["config"];
    assert_eq!(config["features"]["multi_agent"], false);
    let servers = config["mcp_servers"].as_object().unwrap();
    assert_eq!(
        servers["host tools"],
        serde_json::json!({ "enabled": false })
    );
    let (name, bridge) = servers.iter().find(|(n, _)| *n != "host tools").unwrap();
    assert!(name.starts_with("octipus_run_"), "{name}");
    assert_eq!(bridge["command"], command);
    assert_eq!(
        bridge["env_vars"],
        serde_json::json!(["OCTIPUS_AGENT_URL", "OCTIPUS_AGENT_KEY"])
    );
    assert_eq!(config["bypass_hook_trust"], true);
    assert_eq!(
        config["hooks"]["PreToolUse"][0]["hooks"][0]["command"],
        "octipus cli-shell-guard"
    );
}

#[tokio::test]
async fn codex_app_server_relays_a_native_command_approval() {
    use octipus_tools::cli_agent::PermissionFn;
    use serde_json::json;
    use std::sync::Arc;

    let root = tempfile::tempdir().unwrap();
    let mut spec = spec(
        root.path(),
        r#"
        IFS= read -r line
        printf '%s\n' '{"id":1,"result":{}}'
        IFS= read -r line
        IFS= read -r line
        printf '%s\n' '{"id":2,"result":{"thread":{"id":"th"}}}'
        IFS= read -r line
        IFS= read -r line
        printf '%s\n' '{"id":3,"result":{"turn":{"id":"t"}}}'
        printf '%s\n' '{"id":"permit","method":"item/commandExecution/requestApproval","params":{"threadId":"th","turnId":"t","command":"printf hello"}}'
        IFS= read -r line
        case "$line" in
            *'"id":"permit"'*'"decision":"accept"'*) ;;
            *) exit 11 ;;
        esac
        printf '%s\n' '{"method":"item/completed","params":{"threadId":"th","turnId":"t","item":{"type":"agentMessage","id":"a","text":"Approved"}}}'
        printf '%s\n' '{"method":"turn/completed","params":{"threadId":"th","turn":{"id":"t","status":"completed"}}}'
    "#,
    );
    spec.adapter = "Codex CLI".into();
    spec.timeout = Some(Duration::from_secs(3));
    spec.built.codex_app = Some(CodexLaunch {
        thread: serde_json::Map::from_iter([("approvalPolicy".into(), json!("on-request"))]),
        ..CodexLaunch::default()
    });
    let approval: PermissionFn = Arc::new(|request| {
        Box::pin(async move {
            assert_eq!(request["codexNativeApproval"], true);
            assert_eq!(request["request"]["tool_name"], "Bash");
            assert_eq!(request["request"]["input"]["command"], "printf hello");
            Ok(json!({ "response": { "response": { "behavior": "allow" } } }))
        })
    });
    let mut parser = CliOutputParser::new(root.path());
    let outcome = run_cli(&spec, &mut parser, Some(approval), |_| {})
        .await
        .unwrap();
    assert_eq!(outcome.result, RunResult::Completed("Approved".into()));
}

#[tokio::test]
async fn a_codex_that_never_answers_ends_with_a_reason() {
    let root = tempfile::tempdir().unwrap();
    let mut spec = spec(root.path(), "exec sleep 600");
    spec.adapter = "Codex CLI".into();
    spec.timeout = None;
    spec.built.codex_app = Some(CodexLaunch {
        open_limit: Some(Duration::from_millis(200)),
        ..CodexLaunch::default()
    });
    let mut parser = CliOutputParser::new(root.path());
    let outcome = tokio::time::timeout(
        Duration::from_secs(3),
        run_cli(&spec, &mut parser, None, |_| {}),
    )
    .await
    .expect("an unanswered handshake must end")
    .unwrap();
    let error = outcome.run_error.unwrap();
    assert!(error.starts_with("Codex did not open a session"), "{error}");
}

/// Exit code 0 is no proof: the turn was still going.
#[tokio::test]
async fn a_codex_that_leaves_during_its_turn_has_failed() {
    let root = tempfile::tempdir().unwrap();
    let mut spec = spec(
        root.path(),
        r#"printf '%s\n' '{"id":1,"result":{}}' '{"id":2,"result":{"thread":{"id":"th"}}}' '{"id":3,"result":{"turn":{"id":"t1"}}}'"#,
    );
    spec.adapter = "Codex CLI".into();
    spec.timeout = None;
    spec.built.codex_app = Some(CodexLaunch::default());
    let mut parser = CliOutputParser::new(root.path());
    let outcome = run_cli(&spec, &mut parser, None, |_| {}).await.unwrap();
    assert!(
        matches!(&outcome.result, RunResult::Failed(e) if e.contains("before its turn ended")),
        "{outcome:?}"
    );
}

#[test]
fn antigravity_agent_definition_launches_native_mcp_without_node_arguments() {
    let root = tempfile::tempdir().unwrap();
    let (built, command) = native_launch(root.path(), "Antigravity");
    let home = &built.cleanup_paths[0];
    let text =
        std::fs::read_to_string(home.join(".gemini/config/agents/octipus-managed.md")).unwrap();
    let definition: serde_json::Value = serde_json::from_str(text.lines().nth(1).unwrap()).unwrap();
    assert_eq!(definition["mcpServers"][0]["command"], command);
    assert_eq!(definition["mcpServers"][0]["args"], serde_json::json!([]));
    assert_eq!(definition["tools"], serde_json::json!([]));
}

#[test]
fn antigravity_acp_uses_only_the_private_bridge_with_the_long_timeout() {
    use std::os::unix::fs::PermissionsExt;

    let root = tempfile::tempdir().unwrap();
    let original = root.path().join("home/.gemini/config");
    std::fs::create_dir_all(&original).unwrap();
    let inherited = br#"{"mcpServers":{"other":{"command":"irrelevant"}}}"#;
    std::fs::write(original.join("mcp_config.json"), inherited).unwrap();
    let (built, command) = launch_for_version(
        root.path(),
        "Antigravity",
        &CliSettings::default(),
        &|_| None,
        Some("1.6.4\n"),
    );
    let built = built.unwrap();
    let home = &built.cleanup_paths[0];
    let path = home.join(".gemini/config/mcp_config.json");
    let conf: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(conf["mcpServers"].as_object().unwrap().len(), 1);
    let bridge = &conf["mcpServers"]["octipus"];
    assert_eq!(bridge["command"], command);
    assert_eq!(bridge["args"], serde_json::json!([]));
    assert_eq!(bridge["timeoutSeconds"], 7200);
    assert_eq!(bridge["env"]["OCTIPUS_AGENT_URL"], "http://127.0.0.1:1");
    assert!(
        bridge["env"]
            .get("OCTIPUS_AGENT_CALL_LIMIT_SECONDS")
            .is_none()
    );
    assert_eq!(
        built.acp.unwrap().session["mcpServers"],
        serde_json::json!([])
    );
    assert_eq!(
        std::fs::read(original.join("mcp_config.json")).unwrap(),
        inherited
    );
}

#[test]
fn antigravity_selects_acp_only_for_a_verified_version_or_an_explicit_opt_in() {
    let root = tempfile::tempdir().unwrap();
    for (version, mode, acp, managed) in [
        (Some("1.6.4"), None, true, true),
        (Some("1.10.0"), None, true, true),
        (Some("1.6.3"), None, false, false),
        (Some("1.6.4-beta"), None, false, false),
        (None, None, false, false),
        (Some("1.6.4"), Some("stream-json"), false, false),
        (Some("1.6.4"), Some("acp"), true, true),
        (Some("1.6.3"), Some("acp"), true, false),
        (None, Some("acp"), true, false),
    ] {
        let var = |key: &str| {
            if key == "OCTIPUS_ANTIGRAVITY_TRANSPORT" {
                mode.map(str::to_owned)
            } else {
                None
            }
        };
        let (built, _) = launch_for_version(
            root.path(),
            "Antigravity",
            &CliSettings::default(),
            &var,
            version,
        );
        let built = built.unwrap();
        assert_eq!(built.acp.is_some(), acp, "{version:?} {mode:?}");
        assert_eq!(
            built.cleanup_paths[0]
                .join(".gemini/config/mcp_config.json")
                .exists(),
            managed,
            "{version:?} {mode:?}"
        );
    }
}

/// Copilot gets a home that says who is signed in and nothing else of the
/// user's, and starts in an empty directory, not in the project.
#[test]
fn copilot_starts_apart_from_the_users_configuration_and_the_project() {
    let root = tempfile::tempdir().unwrap();
    let user = root.path().join("home/.copilot");
    std::fs::create_dir_all(&user).unwrap();
    std::fs::write(
        user.join("config.json"),
        "// managed\n{\"lastLoggedInUser\":{\"login\":\"me\"},\"trustedFolders\":[\"/w\"],\n\"installedPlugins\":[{\"name\":\"p\"}]}",
    )
    .unwrap();
    let (built, command) = native_launch(root.path(), "Copilot");
    let home = &built.cleanup_paths[0];
    let login: serde_json::Value =
        serde_json::from_slice(&std::fs::read(home.join("config.json")).unwrap()).unwrap();
    assert_eq!(
        login,
        serde_json::json!({ "lastLoggedInUser": { "login": "me" } })
    );
    let agent = std::fs::read_to_string(home.join("agents/octipus-managed.agent.md")).unwrap();
    assert!(agent.contains(r#"tools: ["octipus/*"]"#), "{agent}");
    assert!(
        built.args.contains(&"--available-tools=octipus".to_owned()),
        "{:?}",
        built.args
    );
    let cwd = built.cwd.clone().unwrap();
    assert_ne!(cwd, root.path());
    let entries: Vec<_> = std::fs::read_dir(&cwd)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(entries, [".git"]);
    let acp = built.acp.unwrap();
    assert_eq!(acp.session["cwd"], serde_json::json!(cwd));
    assert_eq!(acp.session["mcpServers"][0]["command"], command);
    assert_eq!(acp.resume, None);
    // History is kept beside the empty directory, so a later run can load it.
    assert_eq!(
        std::fs::read_link(home.join("session-state")).unwrap(),
        cwd.parent().unwrap().join("session-state")
    );

    let settings = CliSettings {
        allowed_tools: Some(vec!["bash".into()]),
        ..CliSettings::default()
    };
    let (refused, _) = launch(root.path(), "Copilot", &settings, &|_| None);
    assert!(refused.unwrap_err().contains("only this session"));
}

/// More than any pipe buffer, so a writer to a CLI that never reads blocks.
fn oversized() -> String {
    "x".repeat(4 * 1024 * 1024) + "\n"
}

#[tokio::test]
async fn timeout_applies_while_initial_prompt_write_is_blocked() {
    let root = tempfile::tempdir().unwrap();
    let mut spec = spec(root.path(), "exec sleep 600");
    spec.built.stdin_prompt = Some(oversized());
    spec.timeout = Some(Duration::from_millis(200));
    let mut parser = CliOutputParser::new(root.path());
    let outcome = tokio::time::timeout(
        Duration::from_secs(3),
        run_cli(&spec, &mut parser, None, |_| {}),
    )
    .await
    .expect("a CLI that never reads its prompt must not bypass the timeout")
    .unwrap();
    assert!(matches!(outcome.result, RunResult::Stopped { .. }));
    assert_eq!(outcome.signal.as_deref(), Some("SIGTERM"));
}

#[tokio::test]
async fn timeout_applies_while_permission_response_write_is_blocked() {
    let root = tempfile::tempdir().unwrap();
    let mut spec = spec(
        root.path(),
        r#"printf '%s\n' '{"type":"control_request","request_id":"qa-request","request":{"subtype":"can_use_tool","tool_name":"Bash","input":{}}}'; exec sleep 600"#,
    );
    spec.built.keep_stdin_open = true;
    spec.timeout = Some(Duration::from_millis(300));
    let permission: octipus_tools::cli_agent::PermissionFn =
        std::sync::Arc::new(|_| Box::pin(async { Ok(serde_json::Value::String(oversized())) }));
    let mut parser = CliOutputParser::new(root.path());
    let outcome = tokio::time::timeout(
        Duration::from_secs(3),
        run_cli(&spec, &mut parser, Some(permission), |_| {}),
    )
    .await
    .expect("a CLI that never reads its permission answer must not bypass the timeout")
    .unwrap();
    assert!(matches!(outcome.result, RunResult::Stopped { .. }));
    assert_eq!(outcome.signal.as_deref(), Some("SIGTERM"));
}

#[tokio::test]
async fn stop_kills_sigterm_resistant_descendant_after_leader_and_pipes_close() {
    let root = tempfile::tempdir().unwrap();
    let _cleanup = GroupCleanup(root.path().join("group-pid"));
    let mut spec = spec(
        root.path(),
        "echo $$ > group-pid; (trap '' TERM; exec sleep 600) </dev/null >/dev/null 2>&1 & echo $! > desc-pid; exec sleep 600",
    );
    spec.timeout = Some(Duration::from_millis(300));
    let mut parser = CliOutputParser::new(root.path());
    let outcome = tokio::time::timeout(
        Duration::from_secs(9),
        run_cli(&spec, &mut parser, None, |_| {}),
    )
    .await
    .expect("run must end after SIGKILL escalation")
    .unwrap();
    assert!(matches!(outcome.result, RunResult::Stopped { .. }));
    assert_eq!(outcome.signal.as_deref(), Some("SIGTERM"));
    let desc = std::fs::read_to_string(root.path().join("desc-pid")).unwrap();
    let proc_dir = std::path::Path::new("/proc").join(desc.trim());
    // Reparented to init: give the reaper a moment.
    for _ in 0..40 {
        if !proc_dir.exists() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let state = std::fs::read_to_string(proc_dir.join("stat")).unwrap_or_default();
    panic!("SIGTERM-resistant descendant survived the stop: {state}");
}

#[tokio::test]
async fn spawn_error_still_removes_runtime_paths() {
    let root = tempfile::tempdir().unwrap();
    let runtime = root.path().join("isolated-runtime");
    std::fs::create_dir(&runtime).unwrap();
    let mut spec = spec(root.path(), "");
    spec.built.binary = root.path().join("missing-cli").display().to_string();
    spec.built.cleanup_paths.push(runtime.clone());
    let mut parser = CliOutputParser::new(root.path());
    let error = run_cli(&spec, &mut parser, None, |_| {}).await.unwrap_err();
    assert!(error.starts_with("Cannot start "), "{error}");
    assert!(
        !runtime.exists(),
        "spawn failure left the runtime path behind"
    );
}
