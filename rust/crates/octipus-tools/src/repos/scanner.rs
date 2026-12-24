//! Repo scanner (src/core/repos/scanner.ts): finds repositories under the
//! workspace roots and builds the record the registry stores. Best-effort:
//! nothing in here fails a scan.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;

use super::java::GradleOptions;
use super::manifests::{Dependency, MANIFEST_FILENAMES, ParsedManifest, parse_manifest};

/// `RepoScanResult`.
#[derive(Clone, Debug)]
pub struct RepoScan {
    pub name: String,
    pub root_path: String,
    pub remote_url: Option<String>,
    pub default_branch: Option<String>,
    pub kind: &'static str,
    pub languages: Vec<String>,
    pub package_name: Option<String>,
    pub dependencies: Vec<Dependency>,
    pub repo_map: String,
    pub has_agents_md: bool,
}

impl RepoScan {
    /// The scan result as Node's object (field order of `scanRepoAt`).
    #[must_use]
    pub fn to_json(&self) -> Value {
        serde_json::json!({
            "name": self.name,
            "rootPath": self.root_path,
            "remoteUrl": self.remote_url,
            "defaultBranch": self.default_branch,
            "kind": self.kind,
            "languages": self.languages,
            "packageName": self.package_name,
            "dependencies": self.dependencies.iter().map(Dependency::to_json).collect::<Vec<_>>(),
            "repoMap": self.repo_map,
            "hasAgentsMd": self.has_agents_md,
        })
    }
}

const APP_FRAMEWORKS: [&str; 13] = [
    "next",
    "react",
    "react-dom",
    "vue",
    "svelte",
    "@angular/core",
    "express",
    "elysia",
    "fastify",
    "@nestjs/core",
    "koa",
    "hono",
    "flutter",
];

/// `REPO_MARKER_FILES`: the manifests plus markers of languages not parsed.
const EXTRA_MARKERS: [&str; 4] = ["Gemfile", "composer.json", "requirements.txt", "setup.py"];

fn markers() -> impl Iterator<Item = &'static str> {
    MANIFEST_FILENAMES.into_iter().chain(EXTRA_MARKERS)
}

/// `GENERATED_DIRS`: build and dependency outputs, never sibling repos.
const GENERATED_DIRS: [&str; 10] = [
    "node_modules",
    "vendor",
    "target",
    "dist",
    "build",
    "out",
    "coverage",
    "__pycache__",
    "site-packages",
    ".gradle",
];

const ENTRY_CANDIDATES: [&str; 12] = [
    "src/index.ts",
    "src/index.js",
    "index.ts",
    "index.js",
    "src/main.ts",
    "src/main.rs",
    "main.go",
    "cmd",
    "app",
    "pages",
    "src/main/java",
    "src/test/java",
];

const SCRIPT_KEYS: [&str; 6] = ["test", "build", "lint", "dev", "start", "typecheck"];

/// `isRepoRoot`: a VCS or known project marker.
#[must_use]
pub fn is_repo_root(dir: &Path) -> bool {
    is_file_or_dir(&dir.join(".git")) || markers().any(|m| is_file(&dir.join(m)))
}

/// `inferRepoKind`.
#[must_use]
pub fn infer_repo_kind(
    parsed: &[ParsedManifest],
    deps: &[Dependency],
    top: &[String],
) -> &'static str {
    let product = deps.iter().any(|d| {
        APP_FRAMEWORKS.contains(&d.name.as_str())
            || d.name
                .starts_with("org.springframework.boot:spring-boot-starter")
            || d.name.starts_with("io.quarkus:quarkus-")
            || d.name.starts_with("io.micronaut:micronaut-")
    });
    if product {
        return "product";
    }
    let has = |m: &str| top.iter().any(|e| e == m);
    let project_marker = !parsed.is_empty() || markers().any(&has);
    if [
        "main.tf",
        "terraform",
        "Chart.yaml",
        "helm",
        "kustomization.yaml",
    ]
    .iter()
    .any(|m| has(m))
        || (!project_marker && has("Dockerfile"))
    {
        return "infra";
    }
    if parsed.iter().any(|p| p.package_name.is_some()) {
        return "library";
    }
    "unknown"
}

/// `buildRepoMapText`.
#[must_use]
pub fn build_repo_map_text(
    top_dirs: &[String],
    entry_points: &[&str],
    commands: &[(String, String)],
    languages: &[String],
) -> String {
    let mut lines = Vec::new();
    if !languages.is_empty() {
        lines.push(format!("Languages: {}", languages.join(", ")));
    }
    if !top_dirs.is_empty() {
        lines.push(format!("Top-level: {}", top_dirs.join(", ")));
    }
    if !entry_points.is_empty() {
        lines.push(format!("Entry points: {}", entry_points.join(", ")));
    }
    if !commands.is_empty() {
        let cmds: Vec<String> = commands
            .iter()
            .map(|(k, v)| format!("{k} (`{v}`)"))
            .collect();
        lines.push(format!("Commands: {}", cmds.join(", ")));
    }
    lines.join("\n")
}

/// `scanRepoAt`: `None` when the directory is not a repo.
#[must_use]
// The steps of Node's function, in its order.
#[allow(clippy::too_many_lines)]
pub fn scan_repo_at(repo_root: &Path) -> Option<RepoScan> {
    let root = canonical_dir(repo_root)?;
    if !is_repo_root(&root) {
        return None;
    }
    let top = safe_readdir(&root);
    let mut parsed: Vec<ParsedManifest> = Vec::new();
    let dir_name = root
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    for m in MANIFEST_FILENAMES {
        if !is_file(&root.join(m)) {
            continue;
        }
        let Some(content) = read_build_companion(&root, m) else {
            continue;
        };
        let gradle = m.starts_with("build.gradle").then(|| GradleOptions {
            default_project_name: Some(dir_name.clone()),
            settings_content: read_build_companion(&root, "settings.gradle")
                .or_else(|| read_build_companion(&root, "settings.gradle.kts")),
            gradle_properties: read_build_companion(&root, "gradle.properties"),
        });
        match parse_manifest(m, &content, gradle.as_ref()) {
            Some(p) => parsed.push(p),
            None => {
                tracing::warn!(manifest = %root.join(m).display(), "repo scan: ignored malformed manifest");
            }
        }
    }
    let mut seen = std::collections::HashSet::new();
    let dependencies: Vec<Dependency> = parsed
        .iter()
        .flat_map(|p| p.dependencies.iter().cloned())
        .filter(|d| seen.insert(format!("{}\0{}", d.manifest, d.name)))
        .collect();
    let package_name = parsed.iter().find_map(|p| p.package_name.clone());
    let mut languages: Vec<String> = Vec::new();
    for p in &parsed {
        if !languages.contains(&p.language) {
            languages.push(p.language.clone());
        }
    }
    let mut commands = read_package_scripts(&root);
    if parsed.iter().any(|p| p.manifest == "pom.xml") {
        let mvn = if is_file(&root.join("mvnw")) {
            "./mvnw"
        } else {
            "mvn"
        };
        set(&mut commands, "maven:test", format!("{mvn} test"));
        set(&mut commands, "maven:build", format!("{mvn} package"));
    }
    if parsed
        .iter()
        .any(|p| p.manifest.starts_with("build.gradle"))
    {
        let gradle = if is_file(&root.join("gradlew")) {
            "./gradlew"
        } else {
            "gradle"
        };
        set(&mut commands, "gradle:test", format!("{gradle} test"));
        set(&mut commands, "gradle:build", format!("{gradle} build"));
    }
    let top_dirs: Vec<String> = top
        .iter()
        .filter(|e| {
            !e.starts_with('.') && !GENERATED_DIRS.contains(&e.as_str()) && is_dir(&root.join(e))
        })
        .take(20)
        .cloned()
        .collect();
    let entry_points: Vec<&str> = ENTRY_CANDIDATES
        .iter()
        .copied()
        .filter(|e| root.join(e).exists())
        .collect();
    let mut warnings: Vec<String> = Vec::new();
    for w in parsed.iter().flat_map(|p| p.warnings.iter()) {
        if !warnings.contains(w) {
            warnings.push(w.clone());
        }
    }
    let mut map = vec![build_repo_map_text(
        &top_dirs,
        &entry_points,
        &commands,
        &languages,
    )];
    map.extend(warnings.iter().map(|w| format!("Dependency analysis: {w}")));
    let kind = infer_repo_kind(&parsed, &dependencies, &top);
    Some(RepoScan {
        name: dir_name,
        root_path: root.to_string_lossy().into_owned(),
        remote_url: git(&root, &["remote", "get-url", "origin"]),
        default_branch: default_branch(&root),
        kind,
        languages,
        package_name,
        dependencies,
        repo_map: map.join("\n"),
        has_agents_md: is_file(&root.join("AGENTS.md")),
    })
}

/// Object key assignment in insertion order (`commands[k] = v`).
fn set(commands: &mut Vec<(String, String)>, key: &str, value: String) {
    match commands.iter_mut().find(|(k, _)| k == key) {
        Some(entry) => entry.1 = value,
        None => commands.push((key.to_owned(), value)),
    }
}

/// `findRepoRoots`: each root that is a repo, plus its immediate non-hidden
/// children that are, sorted.
#[must_use]
pub fn find_repo_roots(roots: &[String]) -> Vec<String> {
    let mut found = std::collections::BTreeSet::new();
    for configured in roots {
        let Some(root) = canonical_dir(Path::new(configured)) else {
            continue;
        };
        if is_repo_root(&root) {
            found.insert(root.to_string_lossy().into_owned());
        }
        for child in safe_readdir(&root) {
            if child.starts_with('.') || GENERATED_DIRS.contains(&child.as_str()) {
                continue;
            }
            let Some(path) = canonical_dir(&root.join(&child)) else {
                continue;
            };
            // A linked child outside the root must be its own workspace root.
            if !path.starts_with(&root) {
                continue;
            }
            if is_repo_root(&path) {
                found.insert(path.to_string_lossy().into_owned());
            }
        }
    }
    found.into_iter().collect()
}

/// `scanRoots`.
#[must_use]
pub fn scan_roots(roots: &[String]) -> Vec<RepoScan> {
    find_repo_roots(roots)
        .iter()
        .filter_map(|r| scan_repo_at(Path::new(r)))
        .collect()
}

/// Build settings read as bounded text, never through a symlink.
fn read_build_companion(root: &Path, filename: &str) -> Option<String> {
    let path = root.join(filename);
    let meta = std::fs::symlink_metadata(&path).ok()?;
    if !meta.is_file() || meta.len() > 400_000 {
        tracing::warn!(path = %path.display(), "repo scan: skipped non-regular or oversized build settings");
        return None;
    }
    match std::fs::read(&path) {
        Ok(bytes) => Some(String::from_utf8_lossy(&bytes).into_owned()),
        Err(err) => {
            tracing::warn!(%err, path = %path.display(), "repo scan: failed to read build settings");
            None
        }
    }
}

/// `readdirSync(dir).sort()`; empty on error.
pub(crate) fn safe_readdir(dir: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .filter_map(Result::ok)
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    // JS sorts by UTF-16 code units.
    names.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
    names
}

fn is_dir(p: &Path) -> bool {
    std::fs::metadata(p).is_ok_and(|m| m.is_dir())
}

fn is_file(p: &Path) -> bool {
    std::fs::symlink_metadata(p).is_ok_and(|m| m.is_file())
}

fn is_file_or_dir(p: &Path) -> bool {
    std::fs::symlink_metadata(p).is_ok_and(|m| m.is_file() || m.is_dir())
}

pub(crate) fn canonical_dir(p: &Path) -> Option<PathBuf> {
    let c = std::fs::canonicalize(p).ok()?;
    is_dir(&c).then_some(c)
}

fn read_package_scripts(root: &Path) -> Vec<(String, String)> {
    let path = root.join("package.json");
    if !is_file(&path) {
        return Vec::new();
    }
    let Ok(text) = std::fs::read_to_string(&path) else {
        return Vec::new();
    };
    let Ok(Value::Object(json)) = serde_json::from_str::<Value>(&text) else {
        return Vec::new();
    };
    let Some(Value::Object(scripts)) = json.get("scripts") else {
        return Vec::new();
    };
    SCRIPT_KEYS
        .iter()
        .filter_map(|k| {
            let v = scripts.get(*k)?.as_str()?;
            (!super::manifests::js_trim(v).is_empty()).then(|| ((*k).to_owned(), v.to_owned()))
        })
        .collect()
}

fn default_branch(root: &Path) -> Option<String> {
    if let Some(head) = git(
        root,
        &[
            "symbolic-ref",
            "--quiet",
            "--short",
            "refs/remotes/origin/HEAD",
        ],
    ) {
        return Some(head.strip_prefix("origin/").unwrap_or(&head).to_owned());
    }
    git(root, &["branch", "--show-current"])
}

/// One git command in the repo: trimmed stdout, `None` on any failure, an
/// empty answer or after 5 s.
fn git(root: &Path, args: &[&str]) -> Option<String> {
    if !is_file_or_dir(&root.join(".git")) {
        return None;
    }
    let mut command = octipus_agent::repo_git::command(root, args)
        .inspect_err(|why| tracing::warn!(%why, "The repository is not read with git"))
        .ok()?;
    let out = run(&mut command.command, Duration::from_secs(5), usize::MAX)?;
    let text = String::from_utf8_lossy(&out).trim().to_owned();
    (!text.is_empty()).then_some(text)
}

/// `execFileSync` with a timeout and a stdout cap: stdout of a successful
/// run, else `None` (non-zero exit, timeout, cap exceeded, spawn error).
pub(crate) fn run(cmd: &mut Command, timeout: Duration, max_stdout: usize) -> Option<Vec<u8>> {
    use std::io::Read as _;
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let ok = stdout.read_to_end(&mut buf).is_ok();
        (ok, buf)
    });
    let start = Instant::now();
    let status = loop {
        if let Ok(Some(status)) = child.try_wait() {
            break Some(status);
        }
        if start.elapsed() >= timeout {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    let (ok, buf) = reader.join().ok()?;
    (status?.success() && ok && buf.len() <= max_stdout).then_some(buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kind_and_map_text() {
        let dep = |n: &str| Dependency {
            name: n.into(),
            version: "1".into(),
            manifest: "package.json".into(),
        };
        assert_eq!(infer_repo_kind(&[], &[dep("react")], &[]), "product");
        assert_eq!(infer_repo_kind(&[], &[], &["Dockerfile".into()]), "infra");
        assert_eq!(
            infer_repo_kind(&[], &[], &["Dockerfile".into(), "Gemfile".into()]),
            "unknown"
        );
        let text = build_repo_map_text(
            &["src".into()],
            &["index.ts"],
            &[("test".into(), "vitest".into())],
            &["typescript".into()],
        );
        assert_eq!(
            text,
            "Languages: typescript\nTop-level: src\nEntry points: index.ts\nCommands: test (`vitest`)"
        );
    }

    #[test]
    fn scans_a_package_repo() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("app");
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::write(
            repo.join("package.json"),
            r#"{"name":"app","scripts":{"test":"vitest","x":"y"},"dependencies":{"express":"4"}}"#,
        )
        .unwrap();
        std::fs::create_dir_all(dir.path().join("node_modules/pkg")).unwrap();
        std::fs::write(dir.path().join("node_modules/pkg/package.json"), "{}").unwrap();
        let roots = find_repo_roots(&[dir.path().to_string_lossy().into_owned()]);
        assert_eq!(roots.len(), 1);
        let scan = scan_repo_at(Path::new(&roots[0])).unwrap();
        assert_eq!(scan.kind, "product");
        assert_eq!(
            scan.repo_map,
            "Languages: javascript\nTop-level: src\nCommands: test (`vitest`)"
        );
        assert_eq!(scan.remote_url, None);
    }
}
