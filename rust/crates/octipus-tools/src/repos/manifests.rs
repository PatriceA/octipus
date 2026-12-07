//! Manifest parsing for the repo registry (src/core/repos/manifests.ts).
//! Pure functions: each parser extracts the package identity and the
//! declared dependency names of one manifest.

use std::collections::HashSet;

use serde_json::{Map, Value};

use super::java::{GradleOptions, parse_gradle_build, parse_maven_pom};

/// One declared dependency (`RepoDependency`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Dependency {
    pub name: String,
    pub version: String,
    pub manifest: String,
}

impl Dependency {
    /// `{ name, version, manifest }` as stored in `workspace_repos.dependencies`.
    #[must_use]
    pub fn to_json(&self) -> Value {
        let mut m = Map::new();
        m.insert("name".into(), Value::from(self.name.as_str()));
        m.insert("version".into(), Value::from(self.version.as_str()));
        m.insert("manifest".into(), Value::from(self.manifest.as_str()));
        Value::Object(m)
    }
}

/// `ParsedManifest`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedManifest {
    pub manifest: String,
    pub package_name: Option<String>,
    pub language: String,
    pub dependencies: Vec<Dependency>,
    /// Static analysis limits shown in the repository map.
    pub warnings: Vec<String>,
}

const PACKAGE_JSON: &str = "package.json";
const CARGO_TOML: &str = "Cargo.toml";
const GO_MOD: &str = "go.mod";
const PYPROJECT: &str = "pyproject.toml";
const PUBSPEC: &str = "pubspec.yaml";

/// `MANIFEST_FILENAMES`, in detection order.
pub const MANIFEST_FILENAMES: [&str; 8] = [
    PACKAGE_JSON,
    CARGO_TOML,
    GO_MOD,
    PYPROJECT,
    PUBSPEC,
    "pom.xml",
    "build.gradle",
    "build.gradle.kts",
];

/// `parseManifest`: `None` when the content is unusable.
#[must_use]
pub fn parse_manifest(
    filename: &str,
    content: &str,
    gradle: Option<&GradleOptions>,
) -> Option<ParsedManifest> {
    match filename {
        PACKAGE_JSON => parse_package_json(content),
        CARGO_TOML => parse_cargo_toml(content),
        GO_MOD => parse_go_mod(content),
        PYPROJECT => parse_pyproject(content),
        PUBSPEC => parse_pubspec(content),
        "pom.xml" => parse_maven_pom(content),
        "build.gradle" | "build.gradle.kts" => Some(parse_gradle_build(
            filename,
            content,
            &gradle.cloned().unwrap_or_default(),
        )),
        _ => None,
    }
}

/// Accumulates unique dependencies (`addDependency`).
pub(crate) struct Deps {
    pub(crate) list: Vec<Dependency>,
    seen: HashSet<String>,
}

impl Deps {
    pub(crate) fn new() -> Self {
        Self {
            list: Vec::new(),
            seen: HashSet::new(),
        }
    }

    pub(crate) fn add(&mut self, name: &str, version: &str, manifest: &str) {
        let clean = js_trim(name);
        if clean.is_empty() || self.seen.contains(clean) {
            return;
        }
        self.seen.insert(clean.to_owned());
        let version = js_trim(version);
        self.list.push(Dependency {
            name: clean.to_owned(),
            version: if version.is_empty() { "*" } else { version }.to_owned(),
            manifest: manifest.to_owned(),
        });
    }
}

/// `String.prototype.trim`.
pub(crate) fn js_trim(s: &str) -> &str {
    s.trim_matches(|c: char| c == '\u{FEFF}' || (c.is_whitespace() && c != '\u{0085}'))
}

/// `nonEmptyString`: a string with non-blank content, trimmed.
fn non_empty(v: Option<&Value>) -> Option<String> {
    let s = js_trim(v?.as_str()?);
    (!s.is_empty()).then(|| s.to_owned())
}

/// `parsePackageJson`.
#[must_use]
pub fn parse_package_json(content: &str) -> Option<ParsedManifest> {
    let Ok(Value::Object(json)) = serde_json::from_str::<Value>(content) else {
        return None;
    };
    let mut deps = Deps::new();
    for field in [
        "dependencies",
        "devDependencies",
        "peerDependencies",
        "optionalDependencies",
    ] {
        let Some(Value::Object(block)) = json.get(field) else {
            continue;
        };
        for (declared, raw) in block {
            let Some(version) = raw.as_str() else {
                continue;
            };
            let (name, version) = npm_dependency(declared, version);
            deps.add(&name, &version, PACKAGE_JSON);
        }
    }
    let ts = non_empty(json.get("types")).is_some()
        || non_empty(json.get("typings")).is_some()
        || deps.list.iter().any(|d| d.name == "typescript");
    Some(ParsedManifest {
        manifest: PACKAGE_JSON.into(),
        package_name: non_empty(json.get("name")),
        language: if ts { "typescript" } else { "javascript" }.into(),
        dependencies: deps.list,
        warnings: Vec::new(),
    })
}

/// `npmDependency`: an alias `npm:@acme/core@^2` names its target.
fn npm_dependency(declared: &str, version: &str) -> (String, String) {
    let Some(rest) = version.strip_prefix("npm:") else {
        return (declared.to_owned(), version.to_owned());
    };
    let target = js_trim(rest);
    let separator = target.rfind('@');
    let scoped_end = if target.starts_with('@') {
        target
            .find('/')
            .map_or(-1, |i| i64::try_from(i).unwrap_or(i64::MAX))
    } else {
        -1
    };
    if let Some(sep) = separator
        && i64::try_from(sep).unwrap_or(i64::MAX) > scoped_end
    {
        let v = &target[sep + 1..];
        return (
            target[..sep].to_owned(),
            if v.is_empty() { "*" } else { v }.to_owned(),
        );
    }
    let name = if target.is_empty() { declared } else { target };
    (name.to_owned(), "*".to_owned())
}

/// A TOML document as JSON-like values (dates become strings, never tables).
fn toml_doc(content: &str) -> Option<Map<String, Value>> {
    let table: toml::Table = content.parse().ok()?;
    match toml_to_json(&toml::Value::Table(table)) {
        Value::Object(m) => Some(m),
        _ => None,
    }
}

fn toml_to_json(v: &toml::Value) -> Value {
    match v {
        toml::Value::String(s) => Value::from(s.as_str()),
        toml::Value::Integer(i) => Value::from(*i),
        toml::Value::Float(f) => octipus_models::js::number(*f),
        toml::Value::Boolean(b) => Value::Bool(*b),
        // A TomlDate is an object in smol-toml but never a table; a string is
        // as far from both as the callers need.
        toml::Value::Datetime(d) => Value::from(d.to_string()),
        toml::Value::Array(a) => Value::Array(a.iter().map(toml_to_json).collect()),
        toml::Value::Table(t) => Value::Object(
            t.iter()
                .map(|(k, v)| (k.clone(), toml_to_json(v)))
                .collect(),
        ),
    }
}

/// `tableAt`.
fn table_at<'a>(root: &'a Map<String, Value>, path: &[&str]) -> Option<&'a Map<String, Value>> {
    let mut current = root;
    for seg in path {
        current = current.get(*seg)?.as_object()?;
    }
    Some(current)
}

/// `parseCargoToml`.
#[must_use]
pub fn parse_cargo_toml(content: &str) -> Option<ParsedManifest> {
    let toml = toml_doc(content)?;
    let package = table_at(&toml, &["package"]);
    let workspace = table_at(&toml, &["workspace"]);
    let mut tables = vec![
        table_at(&toml, &["dependencies"]),
        table_at(&toml, &["dev-dependencies"]),
        table_at(&toml, &["build-dependencies"]),
    ];
    if let Some(targets) = table_at(&toml, &["target"]) {
        for target in targets.values() {
            let Some(target) = target.as_object() else {
                continue;
            };
            tables.push(table_at(target, &["dependencies"]));
            tables.push(table_at(target, &["dev-dependencies"]));
            tables.push(table_at(target, &["build-dependencies"]));
        }
    }
    if package.is_none() && workspace.is_none() && tables.iter().all(Option::is_none) {
        return None;
    }
    let mut deps = Deps::new();
    for table in tables.into_iter().flatten() {
        for (declared, declaration) in table {
            match declaration {
                Value::String(v) => deps.add(declared, v, CARGO_TOML),
                Value::Object(d) => {
                    let name = non_empty(d.get("package")).unwrap_or_else(|| declared.clone());
                    let version = non_empty(d.get("version")).unwrap_or_else(|| "*".into());
                    deps.add(&name, &version, CARGO_TOML);
                }
                _ => {}
            }
        }
    }
    Some(ParsedManifest {
        manifest: CARGO_TOML.into(),
        package_name: package.and_then(|p| non_empty(p.get("name"))),
        language: "rust".into(),
        dependencies: deps.list,
        warnings: Vec::new(),
    })
}

/// A go.mod token: a quoted, back-quoted or bare word.
fn go_token(s: &str) -> Option<(&str, &str)> {
    let s = s.trim_start();
    let end = match s.chars().next()? {
        q @ ('"' | '`') => 1 + s[1..].find(q)? + 1,
        _ => s.find(char::is_whitespace).unwrap_or(s.len()),
    };
    Some((&s[..end], &s[end..]))
}

/// `unquoteGoToken`: one leading and one trailing quote dropped.
fn unquote_go(s: &str) -> &str {
    let s = s.strip_prefix(['"', '`']).unwrap_or(s);
    s.strip_suffix(['"', '`']).unwrap_or(s)
}

/// `parseGoMod`.
#[must_use]
pub fn parse_go_mod(content: &str) -> Option<ParsedManifest> {
    let mut package_name = None;
    let mut deps = Deps::new();
    let mut in_block = false;
    for raw in content.split('\n') {
        let line = js_trim(raw.find("//").map_or(raw, |i| &raw[..i]));
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix("module")
            && rest.starts_with(char::is_whitespace)
            && let Some((token, _)) = go_token(rest)
            && !token.is_empty()
        {
            package_name = Some(unquote_go(token).to_owned());
            continue;
        }
        if let Some(rest) = line.strip_prefix("require")
            && rest.trim_start() == "("
        {
            if in_block {
                return None;
            }
            in_block = true;
            continue;
        }
        if in_block && line == ")" {
            in_block = false;
            continue;
        }
        if in_block || line.starts_with("require ") {
            let req = line.strip_prefix("require ").map_or(line, js_trim);
            if let Some((name, rest)) = go_token(req)
                && rest.starts_with(char::is_whitespace)
                && let Some(version) = rest.split_whitespace().next()
            {
                deps.add(unquote_go(name), version, GO_MOD);
            }
        }
    }
    if in_block {
        return None;
    }
    Some(ParsedManifest {
        manifest: GO_MOD.into(),
        package_name: Some(package_name?),
        language: "go".into(),
        dependencies: deps.list,
        warnings: Vec::new(),
    })
}

/// `parsePyproject`.
#[must_use]
pub fn parse_pyproject(content: &str) -> Option<ParsedManifest> {
    let toml = toml_doc(content)?;
    if toml.is_empty() {
        return None;
    }
    let project = table_at(&toml, &["project"]);
    let poetry = table_at(&toml, &["tool", "poetry"]);
    let package_name = project
        .and_then(|p| non_empty(p.get("name")))
        .or_else(|| poetry.and_then(|p| non_empty(p.get("name"))));
    let mut deps = Deps::new();
    add_pep508(&mut deps, project.and_then(|p| p.get("dependencies")));
    if let Some(optional) = project.and_then(|p| table_at(p, &["optional-dependencies"])) {
        for group in optional.values() {
            add_pep508(&mut deps, Some(group));
        }
    }
    add_poetry(
        &mut deps,
        poetry.and_then(|p| table_at(p, &["dependencies"])),
    );
    if let Some(groups) = poetry.and_then(|p| table_at(p, &["group"])) {
        for group in groups.values() {
            if let Some(group) = group.as_object() {
                add_poetry(&mut deps, table_at(group, &["dependencies"]));
            }
        }
    }
    Some(ParsedManifest {
        manifest: PYPROJECT.into(),
        package_name,
        language: "python".into(),
        dependencies: deps.list,
        warnings: Vec::new(),
    })
}

fn add_pep508(deps: &mut Deps, value: Option<&Value>) {
    let Some(Value::Array(specs)) = value else {
        return;
    };
    for spec in specs.iter().filter_map(Value::as_str) {
        let (name, version) = split_pep508(spec);
        deps.add(&name, &version, PYPROJECT);
    }
}

fn add_poetry(deps: &mut Deps, table: Option<&Map<String, Value>>) {
    let Some(table) = table else {
        return;
    };
    for (name, declaration) in table {
        if name.to_lowercase() == "python" {
            continue;
        }
        match declaration {
            Value::String(v) => deps.add(name, v, PYPROJECT),
            Value::Object(d) => deps.add(
                name,
                &non_empty(d.get("version")).unwrap_or_else(|| "*".into()),
                PYPROJECT,
            ),
            _ => {}
        }
    }
}

/// `splitPep508`: `requests>=2.0; extra` → (`requests`, `>=2.0`).
fn split_pep508(spec: &str) -> (String, String) {
    let cleaned = js_trim(spec.split(';').next().unwrap_or_default());
    let name_end = cleaned
        .find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-')))
        .unwrap_or(cleaned.len());
    if name_end == 0 {
        return (String::new(), "*".into());
    }
    let mut rest = &cleaned[name_end..];
    // An extras list `[...]` (no `]` inside) is skipped.
    if let Some(inner) = rest.strip_prefix('[') {
        match inner.find(']') {
            Some(i) => rest = &inner[i + 1..],
            None => return (String::new(), "*".into()),
        }
    }
    let version = js_trim(rest);
    (
        cleaned[..name_end].to_owned(),
        if version.is_empty() { "*" } else { version }.to_owned(),
    )
}

/// `parsePubspec`.
#[must_use]
pub fn parse_pubspec(content: &str) -> Option<ParsedManifest> {
    let Some(Value::Object(yaml)) = crate::docker::load_yaml(content) else {
        return None;
    };
    let mut deps = Deps::new();
    for field in ["dependencies", "dev_dependencies"] {
        let Some(Value::Object(table)) = yaml.get(field) else {
            continue;
        };
        for (name, declaration) in table {
            match declaration {
                Value::String(v) => deps.add(name, v, PUBSPEC),
                Value::Number(n) => {
                    let text = n
                        .as_f64()
                        .map_or_else(|| n.to_string(), octipus_models::js::number_to_string);
                    deps.add(name, &text, PUBSPEC);
                }
                Value::Object(d) => deps.add(name, &pubspec_constraint(d), PUBSPEC),
                _ => {}
            }
        }
    }
    Some(ParsedManifest {
        manifest: PUBSPEC.into(),
        package_name: non_empty(yaml.get("name")),
        language: "dart".into(),
        dependencies: deps.list,
        warnings: Vec::new(),
    })
}

fn pubspec_constraint(d: &Map<String, Value>) -> String {
    if let Some(v) = non_empty(d.get("version")) {
        return v;
    }
    for (key, prefix) in [("path", "path:"), ("sdk", "sdk:"), ("git", "git:")] {
        if let Some(v) = non_empty(d.get(key)) {
            return format!("{prefix}{v}");
        }
    }
    "*".into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn package_json_aliases_and_language() {
        let m = parse_package_json(
            r#"{"name":" @a/b ","dependencies":{"x":"^1","compat":"npm:@acme/core@^2","typescript":"5"},"devDependencies":{"x":"2"}}"#,
        )
        .unwrap();
        assert_eq!(m.package_name.as_deref(), Some("@a/b"));
        assert_eq!(m.language, "typescript");
        let names: Vec<_> = m
            .dependencies
            .iter()
            .map(|d| (d.name.as_str(), d.version.as_str()))
            .collect();
        assert_eq!(
            names,
            [("x", "^1"), ("@acme/core", "^2"), ("typescript", "5")]
        );
        assert!(parse_package_json("[]").is_none());
    }

    #[test]
    fn cargo_go_pyproject_pubspec() {
        let cargo = parse_cargo_toml(
            "[package]\nname='a'\n[dependencies]\nserde='1'\nfoo={package='bar',version='2'}\n",
        )
        .unwrap();
        assert_eq!(cargo.package_name.as_deref(), Some("a"));
        assert_eq!(cargo.dependencies[1].name, "bar");
        assert!(parse_cargo_toml("[other]\nx=1").is_none());
        let go = parse_go_mod(
            "module example.com/m // c\nrequire (\n\tgithub.com/x/y v1.2.3\n)\nrequire z v0.1.0\n",
        )
        .unwrap();
        assert_eq!(go.package_name.as_deref(), Some("example.com/m"));
        assert_eq!(go.dependencies.len(), 2);
        assert!(parse_go_mod("module m\nrequire (\n").is_none());
        let py = parse_pyproject(
            "[project]\nname='p'\ndependencies=['requests[s]>=2; python_version<\"3\"','x']\n",
        )
        .unwrap();
        assert_eq!(py.dependencies[0].name, "requests");
        assert_eq!(py.dependencies[0].version, ">=2");
        assert_eq!(py.dependencies[1].version, "*");
        let dart =
            parse_pubspec("name: app\ndependencies:\n  a: ^1.0.0\n  b:\n    path: ../b\n  c: 2\n")
                .unwrap();
        let v: Vec<_> = dart
            .dependencies
            .iter()
            .map(|d| d.version.as_str())
            .collect();
        assert_eq!(v, ["^1.0.0", "path:../b", "2"]);
    }
}
