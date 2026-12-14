//! C1bc regressions at the run-profile/approval boundary. No commands execute.
#![allow(clippy::unwrap_used, clippy::expect_used)] // Test fixture construction.
use octipus_tools::run_profile::{
    Call, FlowLabel, GrantCheck, PermissionProfile, StageScope, call_fingerprint, grants_allow,
    profile_allows, profile_explicitly_allows, profile_verification_rewrite,
    verification_command_key,
};
use serde_json::{Value, json};

fn profile(value: &Value) -> PermissionProfile {
    PermissionProfile::parse(value).expect("valid fixture")
}

fn call(command: &str, cwd: &str) -> Call {
    Call {
        tool_id: "shell".into(),
        tool_name: Some("run".into()),
        action: "execute".into(),
        args: Some(
            json!({"command": command, "cwd": cwd})
                .as_object()
                .unwrap()
                .clone(),
        ),
    }
}

#[test]
fn run_scope_checks_normalized_repository_boundaries_for_both_shell_modes() {
    let p =
        profile(&json!({"executionScope": "run", "repoPath": "/repo", "repoPaths": ["/other"]}));
    for (cwd, allowed) in [
        ("/repo", true),
        ("/repo/child/../inside", true),
        ("/other/sub", true),
        ("/repo/../outside", false),
        ("/repo-other", false),
        ("/other/../../outside", false),
        ("/", false),
        ("repo", false),
        ("", false),
    ] {
        for name in ["run", "run_background"] {
            let mut c = call("printf approved", cwd);
            c.tool_name = Some(name.into());
            assert_eq!(profile_allows(&p, &c), allowed, "{cwd:?} {name}");
            assert_eq!(profile_explicitly_allows(&p, &c), allowed);
            assert_eq!(profile_verification_rewrite(&p, &c), None);
        }
    }
}

#[test]
fn commands_scope_never_covers_a_destructive_permission_action() {
    let p = profile(&json!({"repoPath": "/repo", "commands": ["printf approved"]}));
    let c = call("printf approved", "/repo");
    assert!(profile_explicitly_allows(&p, &c));
    for name in ["run", "run_background"] {
        let destructive = Call {
            tool_name: Some(name.into()),
            action: "execute_destructive".into(),
            ..c.clone()
        };
        assert!(!profile_allows(&p, &destructive));
        assert!(!profile_explicitly_allows(&p, &destructive));
        assert_eq!(profile_verification_rewrite(&p, &destructive), None);
    }
}

#[test]
fn fallback_annotation_preserves_verification_target_and_rejects_extra_lines() {
    let approved = "curl --fail --silent https://example.test/health";
    let p = profile(&json!({"repoPath": "/repo", "commands": [approved]}));
    let requested = format!("{approved}\n# octipus-fallback: public health check");
    let c = call(&requested, "/repo");
    assert!(profile_allows(&p, &c));
    assert_eq!(
        profile_verification_rewrite(&p, &c).as_deref(),
        Some(approved)
    );
    for invalid in [
        format!("{requested}\nprintf extra"),
        format!("{approved}\n\nprintf extra\n# octipus-fallback: public health check"),
        format!("{approved}\0\n# octipus-fallback: public health check"),
        requested.replace("/health", "/other"),
    ] {
        let c = call(&invalid, "/repo");
        assert!(!profile_allows(&p, &c), "{invalid:?}");
        assert_eq!(profile_verification_rewrite(&p, &c), None);
    }
    // Transport timing boundaries do not change the read target, but only
    // supported positive integral timeouts may claim verification equivalence.
    for (timeout, valid) in [
        ("1", true),
        ("999", true),
        ("0", false),
        ("1000", false),
        ("-1", false),
        ("1.5", false),
    ] {
        let command = format!("curl --max-time {timeout} https://example.test/health");
        assert_eq!(verification_command_key(&command).is_some(), valid);
    }
}

#[test]
fn grants_bind_effective_cwd_and_all_flow_flags_with_strict_boolean_consent() {
    let c = call("printf approved", "/repo");
    let args = c.args.as_ref().unwrap();
    let scope = StageScope {
        pipeline_id: "p".into(),
        node_key: "testing".into(),
        attempt_id: "a1".into(),
        host_services: false,
    };
    let check = GrantCheck {
        scope: &scope,
        label: FlowLabel {
            secret: true,
            private: true,
            suspicious: true,
        },
        require_flow_consent: true,
        profile_approved_by_caller: true,
    };
    let grant = json!({
        "toolId": "shell", "toolName": "run", "action": "execute",
        "fingerprint": call_fingerprint("shell", "execute", "run", args),
        "nodeKey": "*", "attemptId": "a1", "hostServices": false,
        "flowConsent": {"secret": true, "private": true, "suspicious": true}
    });
    assert!(grants_allow(std::slice::from_ref(&grant), &c, args, &check));
    for flag in ["secret", "private", "suspicious"] {
        for invalid in [json!(false), Value::Null, json!("true"), json!(1)] {
            let mut bad = grant.clone();
            bad["flowConsent"][flag] = invalid;
            assert!(!grants_allow(&[bad], &c, args, &check), "{flag}");
        }
        let mut bad = grant.clone();
        bad["flowConsent"].as_object_mut().unwrap().remove(flag);
        assert!(!grants_allow(&[bad], &c, args, &check));
    }
    let mut scoped = args.clone();
    scoped.insert("cwd".into(), json!("/outside"));
    assert!(!grants_allow(
        std::slice::from_ref(&grant),
        &c,
        &scoped,
        &check
    ));
    scoped.clone_from(args);
    scoped.insert("timeout".into(), json!(999));
    assert!(grants_allow(
        std::slice::from_ref(&grant),
        &c,
        &scoped,
        &check
    ));
    scoped.insert("env".into(), json!({"MODE": "changed"}));
    assert!(!grants_allow(&[grant], &c, &scoped, &check));
}

#[test]
fn profile_schema_accepts_caps_and_rejects_cap_plus_one() {
    for (key, limit, value) in [
        ("repoPaths", 30, "/other"),
        ("commands", 100, "printf approved"),
        ("publicHosts", 30, "example.test"),
    ] {
        let mut input = json!({"repoPath": "/repo"});
        input[key] = json!(vec![value; limit]);
        assert!(PermissionProfile::parse(&input).is_some(), "{key} at cap");
        input[key].as_array_mut().unwrap().push(json!(value));
        assert!(
            PermissionProfile::parse(&input).is_none(),
            "{key} above cap"
        );
    }
}

#[test]
fn run_profile_check_benchmark_keeps_every_decision_correct() {
    let p = profile(&json!({"executionScope": "run", "repoPath": "/repo"}));
    let allowed = call("printf approved", "/repo/sub");
    let refused = call("printf approved", "/repo-other");
    let start = std::time::Instant::now();
    for _ in 0..2_000 {
        assert!(profile_allows(&p, std::hint::black_box(&allowed)));
        assert!(!profile_allows(&p, std::hint::black_box(&refused)));
    }
    eprintln!(
        "4000 run-profile decisions: {:?} (informational, no timing threshold)",
        start.elapsed()
    );
}
