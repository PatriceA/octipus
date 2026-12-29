//! The policy file's cap on vendor CLIs' permission mode, as the launches come
//! out of the argument builder. One test: the cap holds for the whole process.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use octipus_tools::cli_agent::args::{
    self, BuildEnv, BuildRequest, CliConnection, CliSettings, McpLaunch,
};
use octipus_tools::cli_agent::cap::{self, ModeCap};

#[test]
fn a_cap_lowers_the_mode_and_closes_the_ways_around_it() {
    cap::install(ModeCap::Workspace);
    let dir = tempfile::tempdir().unwrap();
    let env = BuildEnv {
        tmp_dir: dir.path().to_owned(),
        home: dir.path().to_owned(),
        mcp: McpLaunch {
            command: "/bin/false".into(),
            args: Vec::new(),
        },
        shell_guard_hook: None,
        var: &|_| None,
    };
    // Codex needs the bridge; the others are built without one.
    let bridge = CliConnection {
        url: "http://127.0.0.1:1".into(),
        working_directory: Some(dir.path().display().to_string()),
        codex_mcp_servers: Some(Vec::new()),
        ..CliConnection::default()
    };
    let launch = |tool: &str, settings: CliSettings| {
        args::build(
            &env,
            BuildRequest {
                tool_name: tool,
                prompt: "hello".into(),
                settings: &settings,
                system_messages: &[],
                system_prompt: None,
                agent_id: None,
                connection: (tool == "Codex CLI").then_some(&bridge),
                resume: None,
                max_token_budget: None,
            },
        )
    };
    let build = |tool: &str, settings: CliSettings| launch(tool, settings).map(|b| b.args);
    let row = |mode: &str| CliSettings {
        permission_mode: Some(mode.into()),
        ..CliSettings::default()
    };
    let after = |args: &[String], flag: &str| {
        args.iter()
            .position(|a| a == flag)
            .and_then(|at| args.get(at + 1).cloned())
    };

    for mode in ["full", "bypassPermissions", "auto", "workspace", ""] {
        let args = build("Claude Code", row(mode)).unwrap();
        let used = after(&args, "--permission-mode").unwrap();
        assert_eq!(used, "acceptEdits", "{mode}");
        assert!(args.iter().any(|a| a == "--setting-sources="), "{args:?}");
    }
    // A mode below the cap stays.
    let args = build("Claude Code", row("safe")).unwrap();
    assert_eq!(after(&args, "--permission-mode").unwrap(), "default");
    // Nothing of the row approves tools past the mode.
    let args = build(
        "Claude Code",
        CliSettings {
            allowed_tools: Some(vec!["Bash".into()]),
            ..row("workspace")
        },
    )
    .unwrap();
    assert!(!args.iter().any(|a| a == "--allowedTools"), "{args:?}");
    let lifted = CliSettings {
        extra_args: Some(vec!["--dangerously-skip-permissions".into()]),
        ..row("safe")
    };
    assert!(build("Claude Code", lifted).is_err());

    let codex = launch("Codex CLI", row("danger-full-access")).unwrap();
    assert_eq!(
        codex.codex_app.unwrap().thread["sandbox"],
        "workspace-write"
    );

    // Vibe's default approves everything, so an empty mode is lowered too.
    let args = build("Mistral Vibe", row("")).unwrap();
    assert_eq!(after(&args, "--agent").unwrap(), "accept-edits");
}
