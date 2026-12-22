//! Repo registry scanner parity: one generated tree of repositories (every
//! manifest kind, every grammar, git ignore rules, symlinks) is scanned by
//! Node's scanner (tests/repos-peer.ts, src/core/repos) and by
//! [`octipus_tools::repos`]. Discovered roots, scan results and symbol
//! indexes (without `indexedAt`) must be equal, with the tree's temp path
//! masked. `fixtures/repos.json` is Node's side, recorded with
//! `RECORD_REPOS_FIXTURE=1`, so the check outlives src/.
//!
//! Needs `git`; the live comparison also needs the repository's
//! `node_modules`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::too_many_lines)]

#[path = "../../octipus-api/tests/common/mod.rs"]
mod common;

use std::path::{Path, PathBuf};
use std::process::Command;

use octipus_tools::repos::{find_repo_roots, index_repo_symbols, scan_roots};
use serde_json::{Map, Value, json};

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/repos.json")
}

fn write(root: &Path, rel: &str, text: &str) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn git(dir: &Path, args: &[&str]) {
    let ok = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap()
        .status
        .success();
    assert!(ok, "git {args:?}");
}

/// The tree both sides scan.
fn build(root: &Path) {
    // npm + TypeScript, a git repo with ignore rules and an origin with a token.
    let web = root.join("web");
    write(
        &web,
        "package.json",
        r#"{"name":"@acme/web","types":"index.d.ts","scripts":{"test":"vitest","build":" ","lint":"biome"},"dependencies":{"react":"^19","core":"npm:@acme/core@^2"},"devDependencies":{"typescript":"5"}}"#,
    );
    write(
        &web,
        "src/index.ts",
        "export const a = 1;\nexport function f() {}\nconst g = function () {};\nexport { g };\nexport default class Main { run() {} #hidden() {} protected p() {} }\nexport abstract class Base { abstract go(): void; }\ndeclare module 'x' { export function y(): void }\nexport enum E { A }\nexport type T = string;\nnamespace NS {}\nexport interface I { m(): void }\n",
    );
    write(&web, "src/view.tsx", "export const View = () => <div/>;\n");
    write(&web, "src/legacy.jsx", "function Old() { return <p/>; }\n");
    write(&web, "src/util.mjs", "export function* gen() {}\n");
    write(
        &web,
        "types/index.d.ts",
        "export declare function decl(): void;\n",
    );
    write(&web, "dist/out.js", "function ignored() {}\n");
    write(&web, "secret.ts", "export const s = 1;\n");
    write(&web, ".gitignore", "secret.ts\n");
    write(&web, "notes.md", "# notes\n");
    write(&web, "AGENTS.md", "guide\n");
    git(&web, &["init", "-q", "-b", "main"]);
    git(
        &web,
        &[
            "remote",
            "add",
            "origin",
            "https://user:token@example.com/acme/web.git",
        ],
    );
    // Cargo workspace member + Rust sources.
    let core = root.join("core");
    write(
        &core,
        "Cargo.toml",
        "[package]\nname = \"acme-core\"\n[dependencies]\nserde = \"1\"\nweb = { package = \"@acme/web\", version = \"0.1\" }\n[target.'cfg(unix)'.dependencies]\nlibc = \"0.2\"\n",
    );
    write(
        &core,
        "src/lib.rs",
        "pub struct S;\nenum Hidden {}\npub type T = u8;\npub trait Tr { fn t(&self); }\nimpl S { pub fn new() -> Self { S } }\npub mod inner { pub const C: u8 = 1; static X: u8 = 2; }\n",
    );
    write(&core, "src/main.rs", "fn main() {}\n");
    // Go module.
    let go = root.join("svc");
    write(
        &go,
        "go.mod",
        "module example.com/svc // the service\n\ngo 1.22\n\nrequire (\n\t\"github.com/acme/x\" v1.0.0\n\tgithub.com/y/z v0.2.0 // indirect\n)\nrequire example.com/one v1.1.1\n",
    );
    write(
        &go,
        "main.go",
        "package main\ntype Server struct{}\ntype Handler interface{}\ntype ID = int\nfunc (s *Server) Serve() {}\nfunc (Server) internal() {}\nfunc main() {}\n",
    );
    write(&go, "cmd/tool/main.go", "package main\nfunc Run() {}\n");
    // Python (PEP 621 + poetry) with a Dockerfile and an infra marker.
    let py = root.join("py");
    write(
        &py,
        "pyproject.toml",
        "[project]\nname = \"Acme.Py\"\ndependencies = [\"requests[security]>=2.0; python_version > '3.8'\", \"acme_core\"]\n[project.optional-dependencies]\ndev = [\"pytest\"]\n[tool.poetry.dependencies]\npython = \"^3.11\"\nhttpx = { version = \"0.27\" }\n",
    );
    write(
        &py,
        "pkg/mod.py",
        "class Public:\n    def method(self): pass\n    @staticmethod\n    def _private(): pass\n@decorator\ndef top(): pass\n_hidden = 1\n",
    );
    // Dart.
    write(
        root,
        "app/pubspec.yaml",
        "name: app\ndependencies:\n  flutter:\n    sdk: flutter\n  http: ^1.2.0\n  local:\n    path: ../local\ndev_dependencies:\n  lints: 3\n",
    );
    // Maven with parent, properties and a profile.
    let mvn = root.join("mvn");
    write(
        &mvn,
        "pom.xml",
        "<?xml version=\"1.0\"?>\n<project xmlns=\"http://maven.apache.org/POM/4.0.0\">\n  <parent><groupId>org.acme</groupId><artifactId>parent</artifactId><version>1.0</version></parent>\n  <artifactId>billing</artifactId>\n  <properties><spring.version>3.2.0</spring.version></properties>\n  <dependencies>\n    <dependency><groupId>org.springframework.boot</groupId><artifactId>spring-boot-starter-web</artifactId><version>${spring.version}</version></dependency>\n    <dependency><groupId>${project.groupId}</groupId><artifactId>shared</artifactId><version>${project.version}</version></dependency>\n    <dependency><groupId>x</groupId><artifactId>${unknown}</artifactId></dependency>\n  </dependencies>\n  <profiles><profile><dependencies/></profile></profiles>\n</project>\n",
    );
    write(&mvn, "mvnw", "#!/bin/sh\n");
    write(
        &mvn,
        "src/main/java/org/acme/Billing.java",
        "package org.acme;\n@Service(\"public\")\npublic class Billing implements Api {\n  public Billing() {}\n  private void hidden() {}\n  void pkg() {}\n  public record Line(int qty) {}\n  enum State { OPEN { void f() {} }, CLOSED; void g() {} }\n}\ninterface Api { int LIMIT = 1; void call(); }\n@interface Marker { String value(); }\n",
    );
    // Gradle (Kotlin DSL) with settings and properties.
    let gradle = root.join("gradle-lib");
    write(
        &gradle,
        "settings.gradle.kts",
        "rootProject.name = \"lib\"\n",
    );
    write(&gradle, "gradle.properties", "grp=org.lib\nver=2.0\n");
    write(
        &gradle,
        "build.gradle.kts",
        "group = \"$grp\"\nversion = \"1\"\ndependencies {\n    implementation(\"com.x:y:${ver}\")\n    api(platform(\"com.bom:bom:1\"))\n    testImplementation(group = \"g\", name = \"n\", version = \"3\")\n    implementation(project(\":other\"))\n    implementation(\"dyn:$missing:1\") // dynamic\n}\n",
    );
    // Infra-only and non-repo directories, a hidden repo, a generated dir.
    write(root, "infra/main.tf", "resource {}\n");
    write(root, "infra/requirements.txt", "x\n");
    write(root, "docs/readme.md", "not a repo\n");
    write(root, ".hidden/package.json", "{}\n");
    write(root, "node_modules/dep/package.json", "{}\n");
    write(root, "broken/package.json", "{not json");
    // A symlinked source file inside a repo is skipped by the symbol index.
    std::os::unix::fs::symlink(core.join("src/main.rs"), core.join("src/link.rs")).unwrap();
}

/// The tree's path masked as `<root>`, and `indexedAt` dropped.
fn mask(value: &Value, root: &str) -> Value {
    match value {
        Value::String(s) => Value::from(s.replace(root, "<root>")),
        Value::Array(a) => Value::Array(a.iter().map(|v| mask(v, root)).collect()),
        Value::Object(m) => Value::Object(
            m.iter()
                .filter(|(k, _)| k.as_str() != "indexedAt")
                .map(|(k, v)| (k.replace(root, "<root>"), mask(v, root)))
                .collect(),
        ),
        other => other.clone(),
    }
}

fn rust_side(root: &str) -> Value {
    let scans = scan_roots(&[root.to_owned()]);
    let mut symbols = Map::new();
    for scan in &scans {
        symbols.insert(scan.root_path.clone(), index_repo_symbols(&scan.root_path));
    }
    json!({
        "roots": find_repo_roots(&[root.to_owned()]),
        "scans": scans.iter().map(octipus_tools::repos::RepoScan::to_json).collect::<Vec<_>>(),
        "symbols": symbols,
    })
}

fn node_side(root: &str) -> Value {
    let repo = common::node_reference();
    let out = Command::new(repo.join("node_modules/.bin/tsx"))
        .arg("--import")
        .arg(repo.join("scripts/md-loader.mjs"))
        .arg(repo.join("rust/crates/octipus-tools/tests/repos-peer.ts"))
        .arg(root)
        .current_dir(&repo)
        .env("TSX_TSCONFIG_PATH", repo.join("tsconfig.json"))
        .env("NODE_ENV", "test")
        .env("LOG_LEVEL", "fatal")
        .output()
        .expect("the repository's node_modules (tsx) is required");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "repos peer failed:\n{stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_str(stdout.lines().last().unwrap()).unwrap()
}

fn tree() -> (tempfile::TempDir, String) {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    build(&root);
    let root = root.to_string_lossy().into_owned();
    (dir, root)
}

fn recorded() -> Value {
    let text = std::fs::read_to_string(fixture())
        .expect("fixtures/repos.json (record with RECORD_REPOS_FIXTURE=1)");
    serde_json::from_str(&text).unwrap()
}

#[test]
fn rust_matches_node() {
    if !common::node_reference()
        .join("node_modules/.bin/tsx")
        .exists()
    {
        eprintln!("skipped: no node_modules (the recorded fixture is checked separately)");
        return;
    }
    let (_dir, root) = tree();
    let node = mask(&node_side(&root), &root);
    let rust = mask(&rust_side(&root), &root);
    assert_eq!(rust, node, "Rust and Node scanned the tree differently");
    if std::env::var_os("RECORD_REPOS_FIXTURE").is_some() {
        let mut text = serde_json::to_string_pretty(&node).unwrap();
        text.push('\n');
        std::fs::write(fixture(), text).unwrap();
    }
    assert_eq!(
        node,
        recorded(),
        "Node moved away from the recorded fixture"
    );
}

/// The crate alone against the recorded fixture (survives phase 6).
#[test]
fn rust_matches_the_recorded_fixture() {
    let (_dir, root) = tree();
    assert_eq!(mask(&rust_side(&root), &root), recorded());
}
