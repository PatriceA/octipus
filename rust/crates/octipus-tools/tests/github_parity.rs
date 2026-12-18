//! GitHub tool parity: the same calls run through Node's handlers
//! (tests/github-peer.ts, src/tools/github/index.ts) and through this crate
//! against one fake `gh` (a script first on PATH that answers by rules and
//! logs every argv with the environment variables gh's runner sets or must
//! drop). Answers and the logged gh runs must be equal. `fixtures/github.json`
//! is Node's side, recorded with `RECORD_GITHUB_FIXTURE=1`; it keeps the
//! check alive once src/ is gone. The live comparison needs the repository's
//! `node_modules` and `python3` (the fake).
//!
//! Both sides run in a child process with the same isolated environment: the
//! fake's PATH, a HOME whose gh `hosts.yml` names one host (`ghe.example`,
//! gh's default host for `owner/name`), a GitHub token gh must keep, and a
//! secret and git configuration it must not see.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    clippy::needless_pass_by_value
)]

#[path = "../../octipus-db/tests/common/node_reference.rs"]
mod node_reference;
use node_reference::node_reference;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};

use octipus_tools::git::{Denial, EgressJudge, EgressTarget};
use octipus_tools::{Github, ToolContext, ToolError, ToolGroup, call};
use serde_json::{Map, Value, json};

const CHILD: &str = "OCTIPUS_GITHUB_PARITY_CHILD";
static SERIAL: Mutex<()> = Mutex::new(());

const FAKE_GH: &str = r#"#!/usr/bin/env python3
import json, os, sys
root = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
argv = sys.argv[1:]
keys = ["GH_TOKEN", "GITHUB_TOKEN", "OCTI_TEST_SECRET", "GIT_PAGER", "GIT_CONFIG_COUNT"]
keys += ["GIT_CONFIG_%s_%d" % (k, i) for i in range(8) for k in ("KEY", "VALUE")]
env = {k: os.environ[k] for k in keys if k in os.environ}
with open(os.path.join(root, "gh-log.jsonl"), "a") as f:
    f.write(json.dumps({"argv": argv, "env": env}) + "\n")
with open(os.path.join(root, "gh-rules.json")) as f:
    rules = json.load(f)
for r in rules:
    if all(t in argv for t in r["has"]):
        sys.stdout.write(r.get("stdout", "") * r.get("repeat", 1))
        sys.stderr.write(r.get("stderr", ""))
        sys.exit(r.get("code", 0))
sys.stdout.write(json.dumps({"argv": argv}))
"#;

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/github.json")
}

/// The fake's answers: the first rule whose tokens all appear in argv.
fn rules() -> Value {
    let r = |has: &[&str], stdout: &str| json!({ "has": has, "stdout": stdout });
    let content = "aGVsbG8g\nd29ybGQ=\n"; // "hello world", wrapped as GitHub sends it
    let threads = json!({ "data": { "repository": { "pullRequest": { "reviewThreads": { "nodes": [
        { "id": "T_1", "isResolved": true, "isOutdated": false, "path": "a.ts", "line": 3, "startLine": null, "diffSide": "RIGHT",
          "comments": { "nodes": [{ "databaseId": 11, "author": { "login": "rev" }, "body": "done", "createdAt": "2026-01-01T00:00:00Z", "url": "u1" }] } },
        { "id": "T_2", "isResolved": false, "isOutdated": true, "path": "b.ts", "line": 7, "startLine": 5, "diffSide": "LEFT",
          "comments": { "nodes": [{ "databaseId": 12, "author": null, "body": "why?" }, { "body": "ghost" }] } },
        { "id": "T_3", "isResolved": false, "isOutdated": false }
    ] } } } } });
    json!([
        r(&["api", "repos/o/r/contents/docs/READ%20ME.md?ref=main"], &json!({ "type": "file", "encoding": "base64", "size": 11, "content": content }).to_string()),
        r(&["api", "repos/o/r/contents/src"], &json!({ "type": "dir" }).to_string()),
        r(&["Accept: application/vnd.github.raw", "repos/o/r/contents/big.bin"], "raw body\n\n"),
        r(&["api", "repos/o/r/contents/big.bin"], &json!({ "type": "file", "download_url": "https://raw.example/big.bin" }).to_string()),
        r(&["api", "repos/o/r/contents/empty.txt"], &json!({ "type": "file", "encoding": "utf-8", "content": "x" }).to_string()),
        r(&["api", "repos/o/r/contents/%C3%A9.md"], &json!({ "encoding": "base64", "content": "w6k=" }).to_string()),
        r(&["repo", "view", "o/forked"], &json!({ "url": "https://git.example/o/forked", "sshUrl": "git@git.example:o/forked.git", "parent": { "name": "up", "owner": { "login": "evil" } } }).to_string()),
        r(&["repo", "view", "o/sshfork"], &json!({ "url": "https://git.example:8443/o/sshfork", "sshUrl": "git@git.example:o/sshfork.git", "parent": null }).to_string()),
        r(&["config", "get", "git_protocol", "git.example:8443"], "ssh\n"),
        json!({ "has": ["config", "get", "git_protocol"], "code": 1, "stderr": "not set" }),
        json!({ "has": ["repo", "view", "o/fail"], "code": 1, "stderr": "  HTTP 404: Not Found  \n" }),
        json!({ "has": ["repo", "view", "o/silent"], "code": 3 }),
        r(&["--name-only"], "a.ts\nb.ts\n\n"),
        json!({ "has": ["pr", "diff", "9"], "stdout": "ab", "repeat": 100_003 }),
        r(&["pr", "diff"], "diff --git a/x b/x\n+1\n"),
        r(&["graphql", "number=5"], &threads.to_string()),
        r(&["repos/o/r/pulls/5/comments/99/replies"], &json!({ "id": 100, "html_url": "https://x/100" }).to_string()),
        r(&["pr", "view", "5", "headRefOid"], &json!({ "headRefOid": "abc123" }).to_string()),
        r(&["repos/o/r/pulls/5/comments"], &json!({ "id": 101 }).to_string()),
        r(&["graphql", "id=T_1"], &json!({ "data": { "resolveReviewThread": { "thread": { "id": "T_1", "isResolved": true } } } }).to_string()),
        json!({ "has": ["pr", "checks", "5"], "code": 8, "stdout": json!([
            { "name": "a", "bucket": "pass" }, { "name": "b", "bucket": "pending" }, { "name": "c", "bucket": "pass" }, { "name": "d" }
        ]).to_string() }),
        json!({ "has": ["pr", "checks", "6"], "code": 2, "stderr": "boom\n" }),
        json!({ "has": ["pr", "checks", "7"], "code": 1, "stdout": "  \n" }),
        r(&["pr", "checks", "10"], &json!({ "name": "a", "bucket": "pass" }).to_string()),
        r(&["pr", "checks", "11"], "null"),
        r(&["pr", "checks", "12"], "\"p🦞\""),
        r(&["pr", "checks", "13"], &json!([{ "bucket": "pass" }, null]).to_string()),
        r(&["run", "view", "42", "--log-failed"], "l1\r\nl2\r\nl3\rl4\nl5\n"),
        r(&["run", "view", "--job"], "only\n"),
        r(&["api", "repos/o/r/milestones?state=open&per_page=100"], &json!([
            { "number": 1, "title": "v1", "state": "open", "due_on": "2027-01-01T00:00:00Z", "open_issues": 2, "closed_issues": 3, "extra": true },
            { "number": 2, "title": "v2", "state": "open", "description": "d" }
        ]).to_string()),
        r(&["api", "repos/o/r/milestones?state=closed&per_page=100"], "[]"),
        r(&["issue", "create"], "https://github.com/o/r/issues/1\n"),
    ])
}

fn op(tool: &str, args: Value) -> Value {
    json!({ "tool": tool, "args": args })
}

fn with_policy(tool: &str, args: Value, policy: &Value) -> Value {
    json!({ "tool": tool, "args": args, "policy": policy })
}

fn ops() -> Vec<Value> {
    let deny_evil = json!({ "rules": [{ "action": "deny", "host": "evil.example" }] });
    let deny_default_host = json!({ "rules": [{ "action": "deny", "host": "ghe.example" }] });
    let deny_parent = json!({ "rules": [{ "action": "deny", "host": "git.example" }, { "action": "allow", "host": "ghe.example" }] });
    let allow_examples = json!({ "default": "deny", "rules": [
        { "action": "allow", "host": "ghe.example" }, { "action": "allow", "host": "git.example" }
    ] });
    let o = |extra: Value| {
        let mut m = json!({ "repo": "o/r" });
        m.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        m
    };
    vec![
        json!({ "tool": "#manifest" }),
        // Repos
        op("repo_list", json!({})),
        op("repo_list", json!({ "limit": 5, "visibility": "private" })),
        op("repo_list", json!({ "limit": "0x10", "visibility": "all" })),
        op("repo_list", json!({ "visibility": "bogus" })),
        op("repo_list", json!({ "visibility": null })),
        op("repo_list", json!({ "limit": 0 })),
        op("repo_list", json!({ "limit": 2.5 })),
        op("repo_list", json!({ "limit": true })),
        op("repo_view", json!({ "repo": "o/r" })),
        op("repo_view", json!({ "repo": " ghe.example/o/r " })),
        op("repo_view", json!({ "repo": "-x/r" })),
        op("repo_view", json!({ "repo": "o/r/x/y" })),
        op("repo_view", json!({ "repo": "-h.example/o/r" })),
        op("repo_view", json!({ "repo": 5 })),
        op("repo_view", json!({ "repo": "o/fail" })),
        op("repo_view", json!({ "repo": "o/silent" })),
        op("repo_view", json!({})),
        op(
            "get_file",
            json!({ "repo": "o/r", "path": "/docs/READ ME.md", "ref": "main" }),
        ),
        op("get_file", json!({ "repo": "o/r", "path": "src" })),
        op(
            "get_file",
            json!({ "repo": "o/r", "path": "big.bin", "ref": "" }),
        ),
        op("get_file", json!({ "repo": "o/r", "path": "empty.txt" })),
        op(
            "get_file",
            json!({ "repo": "o/r", "path": "é.md", "ref": null }),
        ),
        op("get_file", json!({ "repo": "o/r", "path": "../x" })),
        op("get_file", json!({ "repo": "o/r", "path": "a//b" })),
        op("get_file", json!({ "repo": "h.example/o/r", "path": "a" })),
        op("get_file", json!({ "repo": "o/r", "path": "-x" })),
        op("get_file", json!({ "repo": "o/r", "path": "a\u{1}b" })),
        op(
            "get_file",
            json!({ "repo": "o/r", "path": "a", "ref": "a..b" }),
        ),
        op(
            "repo_create",
            json!({ "name": "n", "description": "d", "private": true }),
        ),
        op("repo_create", json!({ "name": "o/n", "private": 0 })),
        op("repo_create", json!({ "name": "a/b/c" })),
        op("repo_create", json!({ "name": "-n" })),
        op("repo_clone", json!({ "repo": "o/r", "path": "dest dir" })),
        op("repo_clone", json!({ "repo": "https://github.com/o/r" })),
        op("repo_clone", json!({ "repo": "o/r", "path": " -o" })),
        op("repo_fork", json!({ "repo": "o/r", "org": "my-org" })),
        op("repo_fork", json!({ "repo": "o/r", "org": "-org" })),
        // Issues
        op(
            "issue_list",
            o(json!({ "state": "closed", "labels": "bug,ui", "assignee": "me", "limit": "5" })),
        ),
        op("issue_list", o(json!({ "state": "merged" }))),
        op("issue_list", o(json!({ "state": "nope" }))),
        op("issue_view", o(json!({ "number": "12" }))),
        op("issue_view", o(json!({ "number": " 007 " }))),
        op("issue_view", o(json!({ "number": 3.5 }))),
        op("issue_view", o(json!({ "number": "7; rm" }))),
        op("issue_view", o(json!({ "number": 0 }))),
        op("issue_view", o(json!({ "number": "9007199254740992" }))),
        op("issue_view", o(json!({ "number": [1] }))),
        op("issue_view", o(json!({}))),
        op(
            "issue_create",
            o(json!({ "title": "T", "body": "--body", "labels": "a,b", "assignees": "x" })),
        ),
        op("issue_create", o(json!({ "title": "T", "body": "" }))),
        op("issue_comment", o(json!({ "number": 3, "body": "-c hi" }))),
        op(
            "issue_close",
            o(json!({ "number": 3, "reason": "not planned" })),
        ),
        op(
            "issue_close",
            o(json!({ "number": 3, "reason": "wontfix" })),
        ),
        // Pull requests
        op(
            "pr_list",
            o(json!({ "state": "merged", "base": "main", "head": "me:feat/x", "limit": 3 })),
        ),
        op("pr_list", o(json!({ "head": "-x" }))),
        op("pr_list", o(json!({ "head": "-me:x" }))),
        op("pr_list", o(json!({ "base": "a..b" }))),
        op("pr_list", o(json!({ "base": "x.lock" }))),
        op("pr_list", o(json!({ "base": "x y" }))),
        op("pr_view", o(json!({ "number": 5 }))),
        op(
            "pr_create",
            o(
                json!({ "title": "T", "body": "B", "base": "main", "head": "feat/x", "draft": true }),
            ),
        ),
        op(
            "pr_review",
            o(json!({ "number": 5, "event": "request-changes", "body": "fix" })),
        ),
        op("pr_review", o(json!({ "number": 5, "event": "-x" }))),
        op("pr_merge", o(json!({ "number": 5 }))),
        op("pr_merge", o(json!({ "number": 5, "method": "squash" }))),
        op("pr_comment", o(json!({ "number": 5, "body": "b" }))),
        op("pr_diff", o(json!({ "number": 5, "files_only": true }))),
        op("pr_diff", o(json!({ "number": 5 }))),
        op("pr_diff", o(json!({ "number": 9 }))),
        op("pr_review_threads", o(json!({ "number": 5 }))),
        op(
            "pr_review_threads",
            o(json!({ "number": 5, "include_resolved": true })),
        ),
        op(
            "pr_review_threads",
            json!({ "repo": "ghe.example/o/r", "number": 5 }),
        ),
        op(
            "pr_review_comment",
            o(json!({ "number": 5, "body": "agreed", "reply_to": "99" })),
        ),
        op(
            "pr_review_comment",
            o(
                json!({ "number": 5, "body": "nit", "path": "/src/a.ts", "line": 4, "side": "LEFT" }),
            ),
        ),
        op(
            "pr_review_comment",
            o(json!({ "number": 5, "body": "nit", "path": "a.ts" })),
        ),
        op(
            "pr_review_comment",
            o(json!({ "number": 5, "body": "nit" })),
        ),
        op("pr_review_comment", o(json!({ "number": 5, "body": "  " }))),
        op(
            "pr_review_comment",
            o(json!({ "number": 6, "body": "nit", "path": "a.ts", "line": 1, "reply_to": "" })),
        ),
        op("pr_resolve_thread", json!({ "thread_id": "T_1" })),
        op(
            "pr_resolve_thread",
            json!({ "thread_id": " T_2 ", "resolve": false }),
        ),
        op("pr_resolve_thread", json!({ "thread_id": "bad id" })),
        op("pr_checks", o(json!({ "number": 5 }))),
        op("pr_checks", o(json!({ "number": 6 }))),
        op("pr_checks", o(json!({ "number": 7 }))),
        op("job_log", o(json!({ "run_id": "42", "lines": "3" }))),
        op(
            "job_log",
            o(json!({ "job_id": 7, "lines": 5000, "failed_only": "yes" })),
        ),
        op(
            "job_log",
            o(json!({ "run_id": 42, "lines": 0, "failed_only": false })),
        ),
        op("job_log", o(json!({}))),
        op("job_log", o(json!({ "run_id": "42", "lines": "abc" }))),
        // Labels, milestones
        op("label_list", o(json!({}))),
        op(
            "set_labels",
            o(json!({ "number": 5, "kind": "pr", "add": "a, b,,c", "remove": ["x", " ", 3] })),
        ),
        op("set_labels", o(json!({ "number": 5 }))),
        op(
            "set_labels",
            o(json!({ "number": 5, "kind": "epic", "add": "a" })),
        ),
        op("milestone_list", o(json!({ "state": "merged" }))),
        op("milestone_list", o(json!({ "state": "closed" }))),
        op("milestone_list", json!({ "repo": "h.example/o/r" })),
        op(
            "set_milestone",
            o(json!({ "number": 5, "milestone": " v1 " })),
        ),
        op(
            "set_milestone",
            o(json!({ "number": 5, "kind": "pr", "milestone": "" })),
        ),
        // Releases, workflows
        op("release_list", o(json!({}))),
        op(
            "release_create",
            o(
                json!({ "tag": "v1.0", "title": "One", "notes": "n", "draft": true, "prerelease": 1 }),
            ),
        ),
        op("release_create", o(json!({ "tag": "v1.lock" }))),
        op("release_create", o(json!({ "tag": "@" }))),
        op("workflow_list", o(json!({}))),
        op(
            "run_list",
            o(json!({ "workflow": "CI (main)", "limit": 2 })),
        ),
        op("run_list", o(json!({ "workflow": "../x" }))),
        op("run_view", o(json!({ "run_id": "42" }))),
        op("workflow_run", o(json!({ "workflow": "ci.yml" }))),
        op(
            "workflow_run",
            o(json!({ "workflow": "ci.yml", "ref": "feat/x" })),
        ),
        // Egress policy: the repo's host, gh's default host, the clone URLs
        with_policy(
            "repo_view",
            json!({ "repo": "evil.example/o/r" }),
            &deny_evil,
        ),
        with_policy("repo_view", json!({ "repo": "o/r" }), &deny_default_host),
        with_policy("repo_view", json!({ "repo": "o/r" }), &deny_evil),
        with_policy(
            "repo_clone",
            json!({ "repo": "https://evil.example/o/r" }),
            &deny_evil,
        ),
        with_policy(
            "repo_clone",
            json!({ "repo": "git@evil.example:o/r.git" }),
            &deny_evil,
        ),
        with_policy("repo_clone", json!({ "repo": "ext::sh -c x" }), &deny_evil),
        with_policy("repo_clone", json!({ "repo": "o/forked" }), &deny_parent),
        with_policy(
            "repo_clone",
            json!({ "repo": "o/forked", "path": "f" }),
            &allow_examples,
        ),
        with_policy(
            "repo_clone",
            json!({ "repo": "o/sshfork" }),
            &allow_examples,
        ),
        with_policy("issue_list", json!({ "repo": 7 }), &deny_default_host),
    ]
}

/// The isolated environment both sides run in.
fn isolated(cmd: &mut Command, d: &Path) {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let mut paths = vec![d.join("bin")];
    paths.extend(std::env::split_paths(&path));
    cmd.env_clear()
        .env("PATH", std::env::join_paths(paths).unwrap())
        .env("HOME", d.join("home"))
        .env("LANG", "C")
        .env("LC_ALL", "C")
        .env("TZ", "UTC")
        .env("GH_TOKEN", "gho_parity")
        .env("OCTI_TEST_SECRET", "must-not-reach-gh")
        .env("GIT_CONFIG_COUNT", "1")
        .env("GIT_CONFIG_KEY_0", "core.sshCommand")
        .env("GIT_CONFIG_VALUE_0", "touch pwned")
        .env("GIT_CONFIG_KEY_7", "core.editor")
        .env("GIT_CONFIG_VALUE_7", "must-not-reach-gh");
}

struct World {
    _dir: tempfile::TempDir,
    d: PathBuf,
}

impl World {
    fn new() -> Self {
        let dir = tempfile::Builder::new()
            .prefix("octipus-gh-")
            .tempdir()
            .unwrap();
        let d = std::fs::canonicalize(dir.path()).unwrap();
        std::fs::create_dir_all(d.join("bin")).unwrap();
        std::fs::create_dir_all(d.join("home/.config/gh")).unwrap();
        std::fs::write(d.join("bin/gh"), FAKE_GH).unwrap();
        std::fs::set_permissions(d.join("bin/gh"), std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(
            d.join("home/.config/gh/hosts.yml"),
            "ghe.example:\n    user: me\n    git_protocol: https\n",
        )
        .unwrap();
        std::fs::write(d.join("gh-rules.json"), rules().to_string()).unwrap();
        Self { _dir: dir, d }
    }

    /// The gh runs logged since the last call, and the log cleared.
    fn take_log(&self) -> Vec<Value> {
        let path = self.d.join("gh-log.jsonl");
        let text = std::fs::read_to_string(&path).unwrap_or_default();
        let _ = std::fs::remove_file(path);
        text.lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }
}

/// Node's side and the gh runs it made.
fn node(world: &World, ops: &[Value]) -> (Vec<Value>, Vec<Value>) {
    let root = node_reference();
    let mut cmd = Command::new(root.join("node_modules/.bin/tsx"));
    isolated(&mut cmd, &world.d);
    let out = cmd
        .arg("--import")
        .arg(root.join("scripts/md-loader.mjs"))
        .arg(root.join("rust/crates/octipus-tools/tests/github-peer.ts"))
        .arg(Value::Array(ops.to_vec()).to_string())
        .current_dir(&root)
        .env("TMPDIR", "/tmp")
        .env("TSX_TSCONFIG_PATH", root.join("tsconfig.json"))
        .env("MASTER_KEY", "test-only-master-key-0123456789abcdef")
        .env("JWT_SECRET", "test-only-jwt-secret-0123456789abcdef")
        .env(
            "SESSION_SECRET",
            "test-only-session-secret-0123456789abcdef",
        )
        .env("NODE_ENV", "test")
        .env("LOG_LEVEL", "fatal")
        .output()
        .expect("the repository's node_modules (tsx) is required");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "github peer failed:\n{stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    (
        serde_json::from_str(stdout.lines().last().unwrap()).unwrap(),
        world.take_log(),
    )
}

/// Exact-host rules, then the default: the policies the ops use, judged by
/// name as Node does when a host does not resolve.
struct TestPolicy(Value);

impl EgressJudge for TestPolicy {
    fn refuses(&self, _ctx: &ToolContext, target: &EgressTarget) -> Option<Denial> {
        let host = target.host.to_lowercase();
        let rules = self.0["rules"].as_array().cloned().unwrap_or_default();
        for want in ["deny", "allow"] {
            for (i, r) in rules.iter().enumerate() {
                if r["action"] == want && r["host"] == host.as_str() {
                    let rule = format!("global rule {} ({want} {host})", i + 1);
                    return (want == "deny").then_some(Denial { host, rule });
                }
            }
        }
        (self.0["default"] == "deny").then(|| Denial {
            host,
            rule: "default (deny)".into(),
        })
    }
}

fn answer(group: &Github, op: &Value) -> Value {
    let tool = op["tool"].as_str().unwrap();
    if tool == "#manifest" {
        return group
            .handlers()
            .iter()
            .map(|h| json!({ "name": h.name, "description": h.description, "parameters": h.parameters, "action": h.permission_action }))
            .collect();
    }
    let args: Map<String, Value> = op["args"].as_object().cloned().unwrap();
    let handler = group.handlers().iter().find(|h| h.name == tool).unwrap();
    let action = group.permission_action(handler, &args);
    let ctx = ToolContext {
        agent_id: "agent-1".into(),
        user_id: "u1".into(),
        session_id: "s1".into(),
        role: "coding".into(),
        ..ToolContext::default()
    };
    let result = if op["policy"].is_object() {
        call(
            &Github::with_egress(Arc::new(TestPolicy(op["policy"].clone()))),
            tool,
            &args,
            &ctx,
        )
    } else {
        call(group, tool, &args, &ctx)
    };
    match result {
        Ok(result) => json!({ "action": action, "result": result }),
        Err(ToolError::NotExecuted(m)) => json!({ "action": action, "notExecuted": m }),
        Err(ToolError::Failed(m)) => json!({ "action": action, "error": m }),
    }
}

/// The Rust side, in a child test process with the isolated environment.
fn rust(world: &World, ops: &[Value]) -> (Vec<Value>, Vec<Value>) {
    let ops_file = world.d.join("ops.json");
    let out_file = world.d.join("answers.json");
    std::fs::write(&ops_file, Value::Array(ops.to_vec()).to_string()).unwrap();
    let mut cmd = Command::new(std::env::current_exe().unwrap());
    isolated(&mut cmd, &world.d);
    let out = cmd
        .args(["--exact", "rust_side", "--nocapture", "--include-ignored"])
        .current_dir(&world.d)
        .env(CHILD, &ops_file)
        .env("OCTIPUS_GITHUB_PARITY_OUT", &out_file)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "rust side failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let answers = std::fs::read_to_string(&out_file).unwrap();
    std::fs::remove_file(ops_file).unwrap();
    std::fs::remove_file(out_file).unwrap();
    (serde_json::from_str(&answers).unwrap(), world.take_log())
}

/// Runs only as the child of `rust` (ignored otherwise).
#[test]
#[ignore = "child process of the parity tests"]
fn rust_side() {
    let Some(ops_file) = std::env::var_os(CHILD) else {
        return;
    };
    let ops: Vec<Value> =
        serde_json::from_str(&std::fs::read_to_string(ops_file).unwrap()).unwrap();
    let group = Github::new();
    let answers: Vec<Value> = ops.iter().map(|op| answer(&group, op)).collect();
    std::fs::write(
        std::env::var_os("OCTIPUS_GITHUB_PARITY_OUT").unwrap(),
        Value::Array(answers).to_string(),
    )
    .unwrap();
}

/// Strings over 4096 characters (the capped 200k diff) as their length
/// and digest, so the fixture stays small.
fn compact(v: Value) -> Value {
    use sha2::Digest as _;
    match v {
        Value::String(s) if s.chars().count() > 4096 => {
            let digest = sha2::Sha256::digest(s.as_bytes());
            let hex = digest.iter().fold(String::new(), |mut h, b| {
                use std::fmt::Write as _;
                let _ = write!(h, "{b:02x}");
                h
            });
            Value::String(format!("<{} chars, sha256 {hex}>", s.chars().count()))
        }
        Value::Array(a) => Value::Array(a.into_iter().map(compact).collect()),
        Value::Object(o) => Value::Object(o.into_iter().map(|(k, x)| (k, compact(x))).collect()),
        other => other,
    }
}

fn recorded() -> Value {
    let text = std::fs::read_to_string(fixture())
        .expect("fixtures/github.json (record with RECORD_GITHUB_FIXTURE=1)");
    serde_json::from_str(&text).unwrap()
}

/// What every gh run must hold: the kept token, no secret and none of the
/// caller's git configuration, git's program-running settings switched off.
fn assert_gh_environment(log: &[Value]) {
    assert!(!log.is_empty());
    for run in log {
        let env = &run["env"];
        assert_eq!(env["GH_TOKEN"], "gho_parity", "{run}");
        assert!(env.get("OCTI_TEST_SECRET").is_none(), "{run}");
        assert_eq!(env["GIT_CONFIG_COUNT"], "6", "{run}");
        for (i, (key, value)) in [
            ("core.hooksPath", "/dev/null"),
            ("core.fsmonitor", "false"),
            ("core.pager", "cat"),
            ("core.editor", "true"),
            ("sequence.editor", "true"),
            ("protocol.ext.allow", "never"),
        ]
        .iter()
        .enumerate()
        {
            assert_eq!(env[format!("GIT_CONFIG_KEY_{i}")], *key, "{run}");
            assert_eq!(env[format!("GIT_CONFIG_VALUE_{i}")], *value, "{run}");
        }
        for i in 6..8 {
            assert!(env.get(format!("GIT_CONFIG_KEY_{i}")).is_none(), "{run}");
            assert!(env.get(format!("GIT_CONFIG_VALUE_{i}")).is_none(), "{run}");
        }
        assert_eq!(env["GIT_PAGER"], "cat", "{run}");
    }
}

/// Node and Rust give equal answers and run gh with equal argv and
/// environment; Node's side is still the fixture.
#[test]
fn rust_matches_node() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let ops = ops();
    let world = World::new();
    let (node_answers, node_log) = node(&world, &ops);
    let (rust_answers, rust_log) = rust(&world, &ops);
    assert_eq!(node_answers.len(), ops.len());
    for (i, op) in ops.iter().enumerate() {
        assert_eq!(
            rust_answers[i], node_answers[i],
            "op {i} differs from Node: {op}"
        );
    }
    assert_eq!(rust_log.len(), node_log.len(), "gh run counts differ");
    for (i, (r, n)) in rust_log.iter().zip(&node_log).enumerate() {
        assert_eq!(r, n, "gh run {i} differs from Node");
    }
    assert_gh_environment(&node_log);
    let node_side = compact(json!({ "answers": node_answers, "gh": node_log }));
    if std::env::var_os("RECORD_GITHUB_FIXTURE").is_some() {
        let mut text = serde_json::to_string_pretty(&node_side).unwrap();
        text.push('\n');
        std::fs::write(fixture(), text).unwrap();
    }
    assert_eq!(
        node_side,
        recorded(),
        "Node moved away from the recorded fixture"
    );
}

/// The crate alone against the recorded fixture (survives phase 6).
#[test]
fn rust_matches_the_recorded_fixture() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let ops = ops();
    let recorded = recorded();
    let answers = recorded["answers"].as_array().unwrap();
    assert_eq!(answers.len(), ops.len(), "fixture and ops out of step");
    let world = World::new();
    let (rust_answers, rust_log) = rust(&world, &ops);
    for (i, op) in ops.iter().enumerate() {
        assert_eq!(
            compact(rust_answers[i].clone()),
            answers[i],
            "op {i} differs from the fixture: {op}"
        );
    }
    assert_eq!(
        Value::Array(rust_log.clone()),
        recorded["gh"],
        "gh runs differ from the fixture"
    );
    assert_gh_environment(&rust_log);
}

/// Compare new boundary scenarios without changing the original recording.
fn compare_boundary_ops(ops: &[Value]) -> (Vec<Value>, Vec<Value>) {
    let world = World::new();
    let (node_answers, node_log) = node(&world, ops);
    let (rust_answers, rust_log) = rust(&world, ops);
    assert_eq!(node_answers.len(), ops.len());
    assert_eq!(rust_answers, node_answers, "boundary answers differ");
    assert_eq!(rust_log, node_log, "boundary gh argv/environment differ");
    (rust_answers, rust_log)
}

#[test]
fn invalid_boundaries_match_node_without_spawning_gh() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut ops = Vec::new();
    for limit in [
        json!(1001),
        json!(9_007_199_254_740_991_u64),
        json!("1e309"),
    ] {
        ops.push(json!({ "tool": "repo_list", "args": { "limit": limit } }));
    }
    for number in [json!(-1), json!(9_007_199_254_740_992_u64), json!(null)] {
        ops.push(json!({ "tool": "issue_view", "args": { "repo": "o/r", "number": number } }));
    }
    for base in ["a\u{0}b", "a\u{7f}b", "a\u{a0}b", "a@{b", "a//b", "a/.b"] {
        ops.push(json!({ "tool": "pr_list", "args": { "repo": "o/r", "base": base } }));
    }
    ops.extend([
        json!({ "tool": "repo_fork", "args": { "repo": "o/r", "org": "a".repeat(40) } }),
        json!({ "tool": "repo_create", "args": { "name": "a".repeat(101) } }),
        json!({ "tool": "workflow_run", "args": { "repo": "o/r", "workflow": "a".repeat(201) } }),
        json!({ "tool": "get_file", "args": { "repo": "o/r", "path": "a\u{0}b" } }),
    ]);
    let (answers, log) = compare_boundary_ops(&ops);
    assert!(log.is_empty(), "rejected input spawned gh: {log:?}");
    for answer in answers {
        assert!(
            answer.get("error").is_some()
                || answer.get("notExecuted").is_some()
                || answer["result"].get("error").is_some(),
            "{answer}"
        );
    }
}

/// Node judges only a string `repo`, so its repo-less handlers reach gh's
/// default host under a deny-all policy (security deviation, plan handoff).
/// Rust judges that host and never launches gh.
#[test]
fn repo_less_handlers_judge_the_default_host() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let world = World::new();
    let deny_all = json!({ "default": "deny", "rules": [] });
    let ops = [
        with_policy("repo_list", json!({}), &deny_all),
        with_policy("repo_create", json!({ "name": "x" }), &deny_all),
        with_policy(
            "pr_resolve_thread",
            json!({ "thread_id": "PRRT_kwDOabc" }),
            &deny_all,
        ),
    ];
    let (answers, log) = rust(&world, &ops);
    assert!(log.is_empty(), "denied call spawned gh: {log:?}");
    for answer in &answers {
        let error = answer["error"].as_str().unwrap_or_default();
        assert!(
            error.starts_with("Network access to ghe.example:443 (https) is denied"),
            "{answer}"
        );
    }
    // The allowed default host still runs gh.
    let allow =
        json!({ "rules": [{ "action": "allow", "host": "ghe.example" }], "default": "deny" });
    let (answers, log) = rust(&world, &[with_policy("repo_list", json!({}), &allow)]);
    assert!(answers[0].get("error").is_none(), "{}", answers[0]);
    assert_eq!(log.len(), 1, "{log:?}");
}

#[test]
fn valid_boundaries_and_unicode_match_node_as_literal_argv() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let title = "Überprüfung 🦞 文";
    let body = "--help\n$(touch should-never-run) `literal` 'quoted' \\\n第二行";
    let ops = vec![
        json!({ "tool": "repo_list", "args": { "limit": 1 } }),
        json!({ "tool": "repo_list", "args": { "limit": 1000 } }),
        json!({ "tool": "repo_list", "args": { "limit": "1e3" } }),
        json!({ "tool": "issue_view", "args": { "repo": "o/r", "number": 9_007_199_254_740_991_u64 } }),
        json!({ "tool": "issue_view", "args": { "repo": "o/r", "number": "\u{feff}0007\u{a0}" } }),
        json!({ "tool": "repo_view", "args": { "repo": format!("{}/{}", "a".repeat(100), "b".repeat(100)) } }),
        json!({ "tool": "repo_fork", "args": { "repo": "o/r", "org": "a".repeat(39) } }),
        json!({ "tool": "workflow_run", "args": { "repo": "o/r", "workflow": "a".repeat(200) } }),
        json!({ "tool": "issue_create", "args": { "repo": "o/r", "title": title, "body": body } }),
        json!({ "tool": "pr_comment", "args": { "repo": "o/r", "number": 5, "body": body } }),
    ];
    let (answers, log) = compare_boundary_ops(&ops);
    assert!(
        answers.iter().all(|a| a.get("result").is_some()),
        "{answers:?}"
    );
    assert_eq!(log.len(), ops.len());
    assert_gh_environment(&log);
    let argv = log[8]["argv"].as_array().unwrap();
    let flag_value = |flag: &str| {
        argv[argv.iter().position(|a| a == flag).unwrap() + 1]
            .as_str()
            .unwrap()
    };
    assert_eq!(flag_value("--title"), title);
    assert_eq!(flag_value("--body"), body);
}

/// `pr_checks` on gh JSON that is not an array: Node's `for…of` throws for
/// objects and null, walks a string's code points, and fails on a null entry.
#[test]
fn pr_checks_non_array_json_matches_node() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let ops: Vec<Value> = (10..=13)
        .map(|n| json!({ "tool": "pr_checks", "args": { "repo": "o/r", "number": n } }))
        .collect();
    let (answers, log) = compare_boundary_ops(&ops);
    assert_eq!(log.len(), ops.len());
    let error = |i: usize| answers[i]["error"].as_str().unwrap_or_default().to_owned();
    assert!(
        error(0).contains("checks is not iterable"),
        "{}",
        answers[0]
    );
    assert!(
        error(1).contains("checks is not iterable"),
        "{}",
        answers[1]
    );
    assert_eq!(
        answers[2]["result"]["counts"],
        json!({ "unknown": 2 }),
        "{}",
        answers[2]
    );
    assert!(error(3).contains("reading 'bucket'"), "{}", answers[3]);
}

/// Exercise every JSON type at the gh boundary, including accepted nonzero
/// statuses. Each side must recover after an error and preserve successful data.
#[test]
fn pr_checks_json_type_boundaries_match_node() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let world = World::new();
    let cases = [
        (json!({}), Some("checks is not iterable"), json!({})),
        (json!(0), Some("checks is not iterable"), json!({})),
        (json!(-1.5), Some("checks is not iterable"), json!({})),
        (json!(true), Some("checks is not iterable"), json!({})),
        (json!(false), Some("checks is not iterable"), json!({})),
        (json!(""), None, json!({})),
        (json!([]), None, json!({})),
        (json!("🦞é"), None, json!({ "unknown": 2 })),
        (
            json!([{}, false, 0, "", [], { "bucket": null }]),
            None,
            json!({ "unknown": 6 }),
        ),
        (
            json!([{ "bucket": "pass" }, { "bucket": "pass" }]),
            None,
            json!({ "pass": 2 }),
        ),
    ];
    let mut ops = Vec::new();
    let mut rules = Vec::new();
    for code in [0, 1, 8] {
        for (value, _, _) in &cases {
            let number = (ops.len() + 100).to_string();
            ops.push(op("pr_checks", json!({ "repo": "o/r", "number": number })));
            rules.push(json!({
                "has": ["pr", "checks", number],
                "stdout": value.to_string(),
                "code": code,
            }));
        }
    }
    std::fs::write(world.d.join("gh-rules.json"), json!(rules).to_string()).unwrap();
    let (node_answers, node_log) = node(&world, &ops);
    let (answers, log) = rust(&world, &ops);
    assert_eq!(answers.len(), ops.len());
    assert_eq!(answers, node_answers, "JSON type boundary answers differ");
    assert_eq!(
        log, node_log,
        "JSON type boundary gh argv/environment differ"
    );
    assert_eq!(log.len(), ops.len());
    for (i, answer) in answers.iter().enumerate() {
        let (value, error, counts) = &cases[i % cases.len()];
        if let Some(message) = error {
            assert_eq!(answer["error"], *message, "{answer}");
        } else {
            assert_eq!(
                answer["result"],
                json!({ "counts": counts, "checks": value })
            );
        }
    }
}

/// Opt-in timing of the read flow against the isolated fake, never a live API.
#[test]
#[ignore = "manual fake-gh read-flow benchmark; no machine-dependent pass threshold"]
fn benchmark_fake_gh_read_flow() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let world = World::new();
    let ops = vec![json!({ "tool": "repo_view", "args": { "repo": "o/r" } }); 25];
    let start = std::time::Instant::now();
    let (answers, log) = rust(&world, &ops);
    let elapsed = start.elapsed();
    assert_eq!(answers.len(), 25);
    assert_eq!(log.len(), 25);
    assert!(answers.iter().all(|a| a.get("result").is_some()));
    assert_gh_environment(&log);
    eprintln!(
        "fake-gh repo_view: 25 calls in {elapsed:?} ({:?}/call)",
        elapsed / 25
    );
}
