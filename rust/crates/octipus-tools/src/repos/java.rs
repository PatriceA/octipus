//! Maven and Gradle manifests (src/core/repos/java-manifests.ts): the raw
//! project model only, no parents, profiles, plugins or script evaluation.
//!
//! The Gradle lexer works on chars where Node works on UTF-16 code units;
//! the two differ only inside masked strings and comments (an astral
//! character masks to one space here, two in Node), never in the slices the
//! callers read.

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use quick_xml::events::Event;
use quick_xml::reader::Reader;
use regress::Regex;

use super::manifests::{Dependency, ParsedManifest};

const MAVEN_MANIFEST: &str = "pom.xml";
const MAVEN_MAX_BYTES: usize = 1_000_000;
const PROPERTY_RESOLUTION_LIMIT: usize = 10;
const PROPERTY_EXPANSION_LIMIT: usize = 16_384;
const PROPERTY_WORK_LIMIT: usize = 200_000;
const UNRESOLVED: &str = "Some Maven properties could not be resolved statically.";
const GRADLE_LIMIT_WARNING: &str = "Static Gradle scan includes standard configurations with literal module dependencies only; custom configurations, version catalogs, project dependencies, applied scripts, and dynamic expressions are not evaluated.";

fn re(pattern: &str, flags: &str) -> Regex {
    Regex::with_flags(pattern, flags).unwrap_or_else(|e| unreachable!("static pattern: {e}"))
}

/// The JS `String.length` of a string (UTF-16 units), for the budgets.
fn units(s: &str) -> usize {
    s.encode_utf16().count()
}

/// `ResolutionBudget`.
struct Budget {
    remaining: usize,
}

impl Budget {
    fn new() -> Self {
        Self {
            remaining: PROPERTY_WORK_LIMIT,
        }
    }

    /// `appendWithinBudget`.
    fn append(&mut self, part: &str, current: &str) -> bool {
        let len = units(part);
        if len > self.remaining || units(current) + len > PROPERTY_EXPANSION_LIMIT {
            self.remaining = self.remaining.saturating_sub(len);
            return false;
        }
        self.remaining -= len;
        true
    }
}

/// `cleanValue`.
fn clean(value: Option<&str>) -> Option<String> {
    let v = super::manifests::js_trim(value?);
    (!v.is_empty()).then(|| v.to_owned())
}

// ── Maven ────────────────────────────────────────────────────────────────

/// An element of the parsed POM: local name, element children, text.
struct XmlEl {
    name: String,
    children: Vec<XmlEl>,
    /// `textContent`: every descendant text and CDATA, in order.
    text: String,
}

fn local_name(qname: &[u8]) -> String {
    let s = String::from_utf8_lossy(qname);
    s.rsplit(':').next().unwrap_or_default().to_owned()
}

fn predefined(name: &str) -> Option<char> {
    Some(match name {
        "lt" => '<',
        "gt" => '>',
        "amp" => '&',
        "apos" => '\'',
        "quot" => '"',
        _ => return None,
    })
}

/// The document element, or `None` for anything xmldom reports as an error.
fn parse_xml(content: &str) -> Option<XmlEl> {
    let text = content.replace("\r\n", "\n").replace('\r', "\n");
    let mut reader = Reader::from_str(&text);
    reader.config_mut().check_end_names = true;
    let mut stack: Vec<XmlEl> = Vec::new();
    let mut root: Option<XmlEl> = None;
    let push_text = |stack: &mut Vec<XmlEl>, t: &str| -> Option<()> {
        if stack.is_empty() {
            // Only blanks may stand outside the document element.
            return t.trim().is_empty().then_some(());
        }
        for el in stack.iter_mut() {
            el.text.push_str(t);
        }
        Some(())
    };
    loop {
        match reader.read_event().ok()? {
            Event::Start(e) => {
                if stack.is_empty() && root.is_some() {
                    return None;
                }
                stack.push(XmlEl {
                    name: local_name(e.name().as_ref()),
                    children: Vec::new(),
                    text: String::new(),
                });
            }
            Event::Empty(e) => {
                let el = XmlEl {
                    name: local_name(e.name().as_ref()),
                    children: Vec::new(),
                    text: String::new(),
                };
                match stack.last_mut() {
                    Some(parent) => parent.children.push(el),
                    None if root.is_none() => root = Some(el),
                    None => return None,
                }
            }
            Event::End(_) => {
                let el = stack.pop()?;
                match stack.last_mut() {
                    Some(parent) => parent.children.push(el),
                    None => root = Some(el),
                }
            }
            Event::Text(t) => push_text(&mut stack, &t.decode().ok()?)?,
            Event::CData(c) => push_text(&mut stack, &c.decode().ok()?)?,
            Event::GeneralRef(r) => {
                let ch = match r.resolve_char_ref().ok()? {
                    Some(c) => c,
                    None => predefined(&r.decode().ok()?)?,
                };
                push_text(&mut stack, ch.encode_utf8(&mut [0; 4]))?;
            }
            Event::Comment(_) | Event::PI(_) | Event::Decl(_) => {}
            Event::DocType(_) => return None,
            Event::Eof => break,
        }
    }
    if !stack.is_empty() {
        return None;
    }
    root
}

impl XmlEl {
    fn child(&self, name: &str) -> Option<&XmlEl> {
        self.children.iter().find(|c| c.name == name)
    }

    /// `directText`: the trimmed text of the first child named `name`.
    fn text_of(&self, name: &str) -> Option<String> {
        clean(Some(&self.child(name)?.text))
    }

    fn has_descendant(&self, name: &str) -> bool {
        self.children
            .iter()
            .any(|c| c.name == name || c.has_descendant(name))
    }
}

/// `parseMavenPom`.
#[must_use]
// The steps of Node's function, in its order.
#[allow(clippy::too_many_lines)]
pub fn parse_maven_pom(content: &str) -> Option<ParsedManifest> {
    static DECL: LazyLock<Regex> = LazyLock::new(|| re(r"<!\s*(?:DOCTYPE|ENTITY)\b", "i"));
    if content.trim().is_empty() || content.len() > MAVEN_MAX_BYTES {
        return None;
    }
    if DECL.find(content).is_some() {
        return None;
    }
    let project = parse_xml(content)?;
    if project.name != "project" {
        return None;
    }
    let parent = project.child("parent");
    let mut properties: HashMap<String, String> = HashMap::new();
    if let Some(props) = project.child("properties") {
        for p in &props.children {
            if let Some(v) = clean(Some(&p.text)) {
                properties.insert(p.name.clone(), v);
            }
        }
    }
    let parent_group = parent.and_then(|p| p.text_of("groupId"));
    let parent_version = parent.and_then(|p| p.text_of("version"));
    let raw_group = project.text_of("groupId").or_else(|| parent_group.clone());
    let raw_artifact = project.text_of("artifactId");
    let raw_version = project
        .text_of("version")
        .or_else(|| parent_version.clone());
    for (names, value) in [
        (
            &["groupId", "project.groupId", "pom.groupId"][..],
            &raw_group,
        ),
        (
            &["artifactId", "project.artifactId", "pom.artifactId"][..],
            &raw_artifact,
        ),
        (
            &["version", "project.version", "pom.version"][..],
            &raw_version,
        ),
        (
            &[
                "parent.groupId",
                "project.parent.groupId",
                "pom.parent.groupId",
            ][..],
            &parent_group,
        ),
        (
            &[
                "parent.version",
                "project.parent.version",
                "pom.parent.version",
            ][..],
            &parent_version,
        ),
    ] {
        if let Some(v) = value {
            for n in names {
                properties.insert((*n).to_owned(), v.clone());
            }
        }
    }

    let mut warnings: Vec<String> = Vec::new();
    let mut warn = |w: &str| {
        if !warnings.iter().any(|x| x == w) {
            warnings.push(w.to_owned());
        }
    };
    let mut budget = Budget::new();
    if parent.is_some() {
        warn(
            "Static Maven scan does not load the parent POM; inherited dependencies may be omitted.",
        );
    }
    if project
        .child("profiles")
        .is_some_and(|p| p.has_descendant("dependencies"))
    {
        warn("Maven profile dependencies are omitted because profile activation is not evaluated.");
    }
    let group = resolve_maven(
        raw_group.as_deref(),
        &properties,
        &mut budget,
        0,
        &HashSet::new(),
    );
    let artifact = resolve_maven(
        raw_artifact.as_deref(),
        &properties,
        &mut budget,
        0,
        &HashSet::new(),
    );
    if group.1 || artifact.1 {
        warn(UNRESOLVED);
    }
    let package_name = match (&group.0, &artifact.0) {
        (Some(g), Some(a)) if usable_coordinate(g) && usable_coordinate(a) => {
            Some(format!("{g}:{a}"))
        }
        _ => None,
    };
    let mut dependencies = Vec::new();
    let mut seen = HashSet::new();
    if let Some(container) = project.child("dependencies") {
        for dep in container.children.iter().filter(|c| c.name == "dependency") {
            let g = resolve_maven(
                dep.text_of("groupId").as_deref(),
                &properties,
                &mut budget,
                0,
                &HashSet::new(),
            );
            let a = resolve_maven(
                dep.text_of("artifactId").as_deref(),
                &properties,
                &mut budget,
                0,
                &HashSet::new(),
            );
            let v = resolve_maven(
                dep.text_of("version").as_deref(),
                &properties,
                &mut budget,
                0,
                &HashSet::new(),
            );
            if g.1 || a.1 || v.1 {
                warn(UNRESOLVED);
            }
            let (Some(gv), Some(av)) = (&g.0, &a.0) else {
                continue;
            };
            if !usable_coordinate(gv) || !usable_coordinate(av) {
                continue;
            }
            let name = format!("{gv}:{av}");
            if !seen.insert(name.clone()) {
                continue;
            }
            let version = if v.1 { None } else { v.0 }.unwrap_or_else(|| "*".into());
            dependencies.push(Dependency {
                name,
                version,
                manifest: MAVEN_MANIFEST.into(),
            });
        }
    }
    Some(ParsedManifest {
        manifest: MAVEN_MANIFEST.into(),
        package_name,
        language: "java".into(),
        dependencies,
        warnings,
    })
}

/// `resolveMavenValue`: (value, unresolved).
fn resolve_maven(
    raw: Option<&str>,
    properties: &HashMap<String, String>,
    budget: &mut Budget,
    depth: usize,
    resolving: &HashSet<String>,
) -> (Option<String>, bool) {
    static PROP: LazyLock<Regex> = LazyLock::new(|| re(r"\$\{([^}]+)\}", "g"));
    static LEFT: LazyLock<Regex> = LazyLock::new(|| re(r"\$\{[^}]+\}", ""));
    let Some(raw) = raw.filter(|r| !r.is_empty()) else {
        return (None, false);
    };
    if depth >= PROPERTY_RESOLUTION_LIMIT {
        return (None, true);
    }
    let mut cursor = 0;
    let mut value = String::new();
    let mut unresolved = false;
    for m in PROP.find_iter(raw) {
        let r = m.range();
        let literal = &raw[cursor..r.start];
        if !budget.append(literal, &value) {
            return (None, true);
        }
        value.push_str(literal);
        let whole = &raw[r.clone()];
        let name = m.group(1).map_or("", |g| raw[g].trim());
        let replacement = properties.get(name).filter(|v| !v.is_empty());
        match replacement {
            Some(rep) if !resolving.contains(name) => {
                let mut next = resolving.clone();
                next.insert(name.to_owned());
                let (resolved, u) = resolve_maven(Some(rep), properties, budget, depth + 1, &next);
                unresolved |= u;
                let text = resolved.unwrap_or_else(|| whole.to_owned());
                if !budget.append(&text, &value) {
                    return (None, true);
                }
                value.push_str(&text);
            }
            _ => {
                unresolved = true;
                if !budget.append(whole, &value) {
                    return (None, true);
                }
                value.push_str(whole);
            }
        }
        cursor = r.end;
    }
    let tail = &raw[cursor..];
    if !budget.append(tail, &value) {
        return (None, true);
    }
    value.push_str(tail);
    let value = super::manifests::js_trim(&value).to_owned();
    unresolved |= LEFT.find(&value).is_some();
    ((!value.is_empty()).then_some(value), unresolved)
}

/// `usableCoordinate`: no `$`, braces, white space or colon.
fn usable_coordinate(v: &str) -> bool {
    !v.is_empty()
        && !v
            .chars()
            .any(|c| matches!(c, '$' | '{' | '}' | ':') || js_space(c))
}

/// JS `\s`.
fn js_space(c: char) -> bool {
    c == '\u{FEFF}' || (c.is_whitespace() && c != '\u{0085}')
}

// ── Gradle ───────────────────────────────────────────────────────────────

/// `GradleManifestOptions`.
#[derive(Clone, Debug, Default)]
pub struct GradleOptions {
    /// settings.gradle(.kts): only a literal `rootProject.name`.
    pub settings_content: Option<String>,
    /// The directory name, when settings declare no root project name.
    pub default_project_name: Option<String>,
    /// gradle.properties, for bounded `$property` interpolation.
    pub gradle_properties: Option<String>,
}

/// `parseGradleBuild`.
#[must_use]
pub fn parse_gradle_build(
    filename: &str,
    content: &str,
    options: &GradleOptions,
) -> ParsedManifest {
    let properties = gradle_properties(options.gradle_properties.as_deref());
    let mut budget = Budget::new();
    let settings =
        gradle_settings_project_name(options.settings_content.as_deref().unwrap_or_default());
    let project = if settings.0 {
        settings.1
    } else {
        clean(options.default_project_name.as_deref())
    };
    let group = gradle_group(content, &properties, &mut budget);
    let mut dependencies = Vec::new();
    let mut seen = HashSet::new();
    for block in top_level_blocks(content, "dependencies") {
        for statement in top_level_statements(&block) {
            let Some(Parsed::Dep(name, version)) =
                dependency_statement(&statement, &properties, &mut budget)
            else {
                continue;
            };
            if !seen.insert(name.clone()) {
                continue;
            }
            dependencies.push(Dependency {
                name,
                version,
                manifest: filename.to_owned(),
            });
        }
    }
    let package_name = match (&group, &project) {
        (Some(g), Some(p)) if usable_gradle_part(g) && usable_gradle_part(p) => {
            Some(format!("{g}:{p}"))
        }
        _ => None,
    };
    ParsedManifest {
        manifest: filename.to_owned(),
        package_name,
        language: "java".into(),
        dependencies,
        warnings: vec![GRADLE_LIMIT_WARNING.to_owned()],
    }
}

/// `gradleSettingsProjectName`: (present, literal value).
fn gradle_settings_project_name(content: &str) -> (bool, Option<String>) {
    static START: LazyLock<Regex> = LazyLock::new(|| re(r"^rootProject\.name\s*=", ""));
    static LIT: LazyLock<Regex> =
        LazyLock::new(|| re(r#"^rootProject\.name\s*=\s*(['"])(.*?)\1\s*$"#, "s"));
    let mut result = (false, None);
    for statement in top_level_statements(content) {
        let stripped = strip_comments(&statement);
        let trimmed = super::manifests::js_trim(&stripped);
        if START.find(trimmed).is_none() {
            continue;
        }
        result = (true, None);
        if let Some(m) = LIT.find(trimmed)
            && let Some(g) = m.group(2)
            && !trimmed[g.clone()].contains('$')
        {
            result.1 = clean(Some(&trimmed[g]));
        }
    }
    result
}

/// `parseGradleGroup`.
fn gradle_group(
    content: &str,
    properties: &HashMap<String, String>,
    budget: &mut Budget,
) -> Option<String> {
    static START: LazyLock<Regex> = LazyLock::new(|| re(r"^group\s*=", ""));
    static LIT: LazyLock<Regex> = LazyLock::new(|| re(r#"^group\s*=\s*(['"])(.*?)\1\s*$"#, "s"));
    let mut assignment: (bool, Option<String>) = (false, None);
    for statement in top_level_statements(content) {
        let stripped = strip_comments(&statement);
        let trimmed = super::manifests::js_trim(&stripped);
        if START.find(trimmed).is_none() {
            continue;
        }
        assignment = (true, None);
        if let Some(m) = LIT.find(trimmed)
            && let Some(g) = m.group(2)
        {
            assignment.1 =
                resolve_gradle(Some(&trimmed[g]), properties, budget, 0, &HashSet::new());
        }
    }
    if assignment.0 {
        assignment.1
    } else {
        let raw = properties.get("group").cloned();
        resolve_gradle(raw.as_deref(), properties, budget, 0, &HashSet::new())
    }
}

/// `parseGradleProperties`.
fn gradle_properties(content: Option<&str>) -> HashMap<String, String> {
    static LINE: LazyLock<Regex> =
        LazyLock::new(|| re(r"^([^:=\s]+)(?:\s*(?:=|:)\s*|\s+)(.*)$", ""));
    let mut out = HashMap::new();
    let Some(content) = content else {
        return out;
    };
    for raw in content.split('\n') {
        let raw = raw.strip_suffix('\r').unwrap_or(raw);
        let line = super::manifests::js_trim(raw);
        if line.is_empty() || line.starts_with('#') || line.starts_with('!') {
            continue;
        }
        if let Some(m) = LINE.find(line)
            && let (Some(k), Some(v)) = (m.group(1), m.group(2))
        {
            out.insert(
                super::manifests::js_trim(&line[k]).to_owned(),
                super::manifests::js_trim(&line[v]).to_owned(),
            );
        }
    }
    out
}

/// `resolveGradleValue`.
fn resolve_gradle(
    raw: Option<&str>,
    properties: &HashMap<String, String>,
    budget: &mut Budget,
    depth: usize,
    resolving: &HashSet<String>,
) -> Option<String> {
    static PROP: LazyLock<Regex> =
        LazyLock::new(|| re(r"\$\{([A-Za-z_][\w.]*)\}|\$([A-Za-z_][\w.]*)", "g"));
    let raw = raw.filter(|r| !r.is_empty())?;
    if depth >= PROPERTY_RESOLUTION_LIMIT {
        return None;
    }
    let mut cursor = 0;
    let mut value = String::new();
    for m in PROP.find_iter(raw) {
        let r = m.range();
        let literal = &raw[cursor..r.start];
        if !budget.append(literal, &value) {
            return None;
        }
        value.push_str(literal);
        let name = m.group(1).or_else(|| m.group(2)).map(|g| &raw[g])?;
        let replacement = properties.get(name)?;
        if resolving.contains(name) {
            return None;
        }
        let mut next = resolving.clone();
        next.insert(name.to_owned());
        let resolved = resolve_gradle(Some(replacement), properties, budget, depth + 1, &next)?;
        if !budget.append(&resolved, &value) {
            return None;
        }
        value.push_str(&resolved);
        cursor = r.end;
    }
    let tail = &raw[cursor..];
    if !budget.append(tail, &value) {
        return None;
    }
    value.push_str(tail);
    clean(Some(&value))
}

enum Parsed {
    Dep(String, String),
    Dynamic,
}

/// `parseGradleDependencyStatement`: `None` for nothing to record.
fn dependency_statement(
    raw: &str,
    properties: &HashMap<String, String>,
    budget: &mut Budget,
) -> Option<Parsed> {
    static CALL: LazyLock<Regex> = LazyLock::new(|| re(r"^([A-Za-z_][\w]*)\s*([\s\S]+)$", ""));
    static PLATFORM: LazyLock<Regex> = LazyLock::new(|| {
        re(
            r#"^(?:\(\s*)?(?:platform|enforcedPlatform)\s*\(\s*(['"])(.*?)\1\s*\)\s*\)?$"#,
            "s",
        )
    });
    static STRING: LazyLock<Regex> =
        LazyLock::new(|| re(r#"^(?:\(\s*)?(['"])(.*?)\1\s*\)?$"#, "s"));
    let stripped = strip_comments(raw);
    let statement = super::manifests::js_trim(&stripped);
    if statement.is_empty() || statement.starts_with("constraints") {
        return None;
    }
    let m = CALL.find(statement)?;
    let config = &statement[m.group(1)?];
    let expression = strip_dependency_closure(super::manifests::js_trim(&statement[m.group(2)?]));
    if !known_configuration(config) || expression.is_empty() {
        return (!expression.is_empty()).then_some(Parsed::Dynamic);
    }
    if let Some(p) = PLATFORM.find(&expression) {
        return Some(coordinate(&expression[p.group(2)?], properties, budget));
    }
    if let Some(s) = STRING.find(&expression) {
        return Some(coordinate(&expression[s.group(2)?], properties, budget));
    }
    let group = named_argument(&expression, "group");
    let name = named_argument(&expression, "name");
    if let (Some(group), Some(name)) = (group, name)
        && only_named_arguments(&expression)
    {
        let g = resolve_gradle(Some(&group), properties, budget, 0, &HashSet::new());
        let n = resolve_gradle(Some(&name), properties, budget, 0, &HashSet::new());
        let (Some(g), Some(n)) = (g, n) else {
            return Some(Parsed::Dynamic);
        };
        if !usable_gradle_part(&g) || !usable_gradle_part(&n) {
            return Some(Parsed::Dynamic);
        }
        let version = named_argument(&expression, "version");
        let version = resolve_gradle(version.as_deref(), properties, budget, 0, &HashSet::new())
            .unwrap_or_else(|| "*".into());
        return Some(Parsed::Dep(format!("{g}:{n}"), version));
    }
    Some(Parsed::Dynamic)
}

/// `namedGradleArgument`.
fn named_argument(expression: &str, name: &str) -> Option<String> {
    let pattern = re(
        &format!(r#"(?:^|[,\s(]){name}\s*(?::|=)\s*(['"])(.*?)\1"#),
        "s",
    );
    let m = pattern.find(expression)?;
    Some(expression[m.group(2)?].to_owned())
}

/// `onlyNamedGradleArguments`.
fn only_named_arguments(expression: &str) -> bool {
    static ARG: LazyLock<Regex> =
        LazyLock::new(|| re(r#"(?:group|name|version)\s*(?::|=)\s*(['"])(.*?)\1"#, "gs"));
    let mut rest = String::new();
    let mut cursor = 0;
    for m in ARG.find_iter(expression) {
        rest.push_str(&expression[cursor..m.range().start]);
        cursor = m.range().end;
    }
    rest.push_str(&expression[cursor..]);
    rest.chars()
        .all(|c| matches!(c, '(' | ')' | ',') || js_space(c))
}

/// `isKnownGradleConfiguration`.
fn known_configuration(name: &str) -> bool {
    static KNOWN: LazyLock<Regex> = LazyLock::new(|| {
        re(
            r"^(?:api|implementation|compileOnly|runtimeOnly|annotationProcessor|compile|runtime|testCompile|testRuntime|classpath|developmentOnly|testAndDevelopmentOnly|kapt(?:Test|AndroidTest|Debug|Release)?|ksp(?:Test|AndroidTest|Debug|Release)?|coreLibraryDesugaring|lintChecks|[A-Za-z][\w]*(?:Api|Implementation|CompileOnly|RuntimeOnly|AnnotationProcessor|Kapt|Ksp))$",
            "",
        )
    });
    KNOWN.find(name).is_some()
}

/// `stripGradleDependencyClosure`: a trailing top-level `{ … }` dropped.
fn strip_dependency_closure(expression: &str) -> String {
    let chars: Vec<char> = expression.chars().collect();
    let mask = structural_mask(&chars);
    let mut parentheses = 0usize;
    for (i, &c) in mask.iter().enumerate() {
        match c {
            '(' => parentheses += 1,
            ')' => parentheses = parentheses.saturating_sub(1),
            '{' if parentheses == 0 => {
                if let Some(close) = matching_brace(&mask, i)
                    && mask[close + 1..].iter().all(|c| js_space(*c))
                {
                    let head: String = chars[..i].iter().collect();
                    return super::manifests::js_trim(&head).to_owned();
                }
            }
            _ => {}
        }
    }
    expression.to_owned()
}

/// `gradleCoordinate`.
fn coordinate(raw: &str, properties: &HashMap<String, String>, budget: &mut Budget) -> Parsed {
    let full = resolve_gradle(Some(raw), properties, budget, 0, &HashSet::new());
    let source = full.as_deref().unwrap_or(raw);
    let parts: Vec<&str> = source.split(':').collect();
    if parts.len() < 2 {
        return Parsed::Dynamic;
    }
    let group = resolve_gradle(Some(parts[0]), properties, budget, 0, &HashSet::new());
    let artifact = resolve_gradle(Some(parts[1]), properties, budget, 0, &HashSet::new());
    let (Some(g), Some(a)) = (group, artifact) else {
        return Parsed::Dynamic;
    };
    if !usable_gradle_part(&g) || !usable_gradle_part(&a) {
        return Parsed::Dynamic;
    }
    let raw_version = parts[2..].join(":");
    let version = resolve_gradle(Some(&raw_version), properties, budget, 0, &HashSet::new())
        .unwrap_or_else(|| "*".into());
    Parsed::Dep(format!("{g}:{a}"), version)
}

/// `usableGradlePart`.
fn usable_gradle_part(v: &str) -> bool {
    !v.is_empty() && !v.chars().any(|c| c == ':' || js_space(c))
}

/// `topLevelBlocks`: the bodies of `name { … }` blocks at script top level.
fn top_level_blocks(content: &str, name: &str) -> Vec<String> {
    let chars: Vec<char> = content.chars().collect();
    let mask = structural_mask(&chars);
    let name_chars: Vec<char> = name.chars().collect();
    let control_starts = unbraced_control_body_starts(&chars);
    let word = |c: Option<&char>| c.is_some_and(|c| c.is_ascii_alphanumeric() || *c == '_');
    let mut blocks = Vec::new();
    let (mut depth, mut parentheses, mut statement_start) = (0usize, 0usize, 0usize);
    let mut i = 0;
    while i < mask.len() {
        match mask[i] {
            '{' => depth += 1,
            '}' => depth = depth.saturating_sub(1),
            '(' => parentheses += 1,
            ')' => parentheses = parentheses.saturating_sub(1),
            '\n' | ';' if depth == 0 && parentheses == 0 => statement_start = i + 1,
            _ if depth == 0 && parentheses == 0 && mask[i..].starts_with(&name_chars) => {
                let before = if i == 0 { None } else { mask.get(i - 1) };
                let after = mask.get(i + name_chars.len());
                let mut prev = i;
                while prev > 0 && js_space(mask[prev - 1]) {
                    prev -= 1;
                }
                let dotted = prev > 0 && mask[prev - 1] == '.';
                let preceded = mask[statement_start..i].iter().any(|c| !js_space(*c));
                if !word(before)
                    && !word(after)
                    && !dotted
                    && !preceded
                    && !control_starts.contains(&statement_start)
                {
                    let mut open = i + name_chars.len();
                    while mask.get(open).is_some_and(|c| js_space(*c)) {
                        open += 1;
                    }
                    if mask.get(open) == Some(&'{')
                        && let Some(close) = matching_brace(&mask, open)
                    {
                        blocks.push(chars[open + 1..close].iter().collect());
                        i = close + 1;
                        continue;
                    }
                }
            }
            _ => {}
        }
        i += 1;
    }
    blocks
}

/// `unbracedControlBodyStarts`: statements that are the body of an
/// unbraced `if (…)`, `for`, `while`, `when`, `else` or `do`.
fn unbraced_control_body_starts(chars: &[char]) -> HashSet<usize> {
    static CONTROL: LazyLock<Regex> =
        LazyLock::new(|| re(r"^(?:(?:if|for|while|when)\s*\([\s\S]*\)|else|do)\s*$", ""));
    let mut starts = HashSet::new();
    let mut previous = String::new();
    for (start, end) in statement_ranges(chars) {
        let text: String = chars[start..end].iter().collect();
        let stripped = strip_comments(&text);
        let statement = super::manifests::js_trim(&stripped);
        if statement.is_empty() {
            continue;
        }
        if CONTROL.find(&previous).is_some() {
            starts.insert(start);
        }
        statement.clone_into(&mut previous);
    }
    starts
}

fn matching_brace(mask: &[char], open: usize) -> Option<usize> {
    let mut depth = 0usize;
    for (i, &c) in mask.iter().enumerate().skip(open) {
        if c == '{' {
            depth += 1;
        } else if c == '}' {
            depth = depth.saturating_sub(1);
            if depth == 0 {
                return Some(i);
            }
        }
    }
    None
}

/// `topLevelStatements`.
fn top_level_statements(content: &str) -> Vec<String> {
    let chars: Vec<char> = content.chars().collect();
    statement_ranges(&chars)
        .into_iter()
        .map(|(s, e)| chars[s..e].iter().collect())
        .collect()
}

/// `topLevelStatementRanges`: split at top-level newlines and semicolons.
fn statement_ranges(chars: &[char]) -> Vec<(usize, usize)> {
    let mask = structural_mask(chars);
    let mut out = Vec::new();
    let (mut start, mut braces, mut parentheses) = (0usize, 0usize, 0usize);
    for (i, &c) in mask.iter().enumerate() {
        match c {
            '{' => braces += 1,
            '}' => braces = braces.saturating_sub(1),
            '(' => parentheses += 1,
            ')' => parentheses = parentheses.saturating_sub(1),
            _ => {}
        }
        if (c == '\n' || c == ';') && braces == 0 && parentheses == 0 {
            out.push((start, i));
            start = i + 1;
        }
    }
    out.push((start, chars.len()));
    out
}

fn structural_mask(chars: &[char]) -> Vec<char> {
    lex(chars, true)
}

fn strip_comments(content: &str) -> String {
    let chars: Vec<char> = content.chars().collect();
    lex(&chars, false).into_iter().collect()
}

/// `lexGradle`: comments become spaces (newlines kept); with
/// `mask_strings`, string literals too.
fn lex(chars: &[char], mask_strings: bool) -> Vec<char> {
    let mut out = chars.to_vec();
    let at = |i: usize| chars.get(i).copied();
    let mut i = 0;
    while i < chars.len() {
        if at(i) == Some('/') && at(i + 1) == Some('/') {
            while i < chars.len() && chars[i] != '\n' {
                out[i] = ' ';
                i += 1;
            }
            continue;
        }
        if at(i) == Some('/') && at(i + 1) == Some('*') {
            out[i] = ' ';
            out[i + 1] = ' ';
            i += 2;
            while i < chars.len() && !(chars[i] == '*' && at(i + 1) == Some('/')) {
                if chars[i] != '\n' {
                    out[i] = ' ';
                }
                i += 1;
            }
            if i < chars.len() {
                out[i] = ' ';
                if i + 1 < chars.len() {
                    out[i + 1] = ' ';
                }
                i += 2;
            }
            continue;
        }
        let quote = chars[i];
        if !matches!(quote, '"' | '\'' | '`') {
            i += 1;
            continue;
        }
        let triple = at(i + 1) == Some(quote) && at(i + 2) == Some(quote);
        let width = if triple { 3 } else { 1 };
        if mask_strings {
            out[i..(i + width).min(chars.len())].fill(' ');
        }
        i += width;
        while i < chars.len() {
            if !triple && chars[i] == '\\' {
                if mask_strings {
                    out[i] = ' ';
                }
                i += 1;
                if i < chars.len() {
                    if mask_strings {
                        out[i] = ' ';
                    }
                    i += 1;
                }
                continue;
            }
            let closes = if triple {
                chars[i] == quote && at(i + 1) == Some(quote) && at(i + 2) == Some(quote)
            } else {
                chars[i] == quote
            };
            if closes {
                if mask_strings {
                    out[i..(i + width).min(chars.len())].fill(' ');
                }
                i += width;
                break;
            }
            if mask_strings {
                out[i] = ' ';
            }
            i += 1;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maven_properties_parent_and_profiles() {
        let pom = r"<?xml version='1.0'?>
<project xmlns='http://maven.apache.org/POM/4.0.0'>
  <parent><groupId>org.p</groupId><version>1.0</version></parent>
  <artifactId>app</artifactId>
  <properties><lib.version>2.&amp;1</lib.version></properties>
  <dependencies>
    <dependency><groupId>${project.groupId}</groupId><artifactId>core</artifactId><version>${lib.version}</version></dependency>
    <dependency><groupId>x</groupId><artifactId>y</artifactId><version>${missing}</version></dependency>
  </dependencies>
  <profiles><profile><dependencies/></profile></profiles>
</project>";
        let m = parse_maven_pom(pom).unwrap();
        assert_eq!(m.package_name.as_deref(), Some("org.p:app"));
        assert_eq!(m.dependencies[0].name, "org.p:core");
        assert_eq!(m.dependencies[0].version, "2.&1");
        assert_eq!(m.dependencies[1].version, "*");
        assert_eq!(m.warnings.len(), 3);
        assert!(parse_maven_pom("<!DOCTYPE x><project/>").is_none());
        assert!(parse_maven_pom("<project><a></project>").is_none());
        assert!(parse_maven_pom("<other/>").is_none());
    }

    #[test]
    fn gradle_literal_dependencies() {
        let build = r#"
group = "org.example"
// implementation "commented:out:1"
dependencies {
    implementation "com.a:b:${aVersion}"
    api(platform("com.p:bom:3"))
    testImplementation group: 'g', name: 'n', version: '1'
    implementation project(':lib')
    custom "x:y:1"
    implementation("c:d:2") { exclude group: "e" }
}
if (x)
dependencies { implementation "skip:me:1" }
"#;
        let m = parse_gradle_build(
            "build.gradle",
            build,
            &GradleOptions {
                settings_content: Some("rootProject.name = 'demo'".into()),
                default_project_name: Some("dir".into()),
                gradle_properties: Some("aVersion=1.2\n".into()),
            },
        );
        assert_eq!(m.package_name.as_deref(), Some("org.example:demo"));
        let deps: Vec<_> = m
            .dependencies
            .iter()
            .map(|d| format!("{}@{}", d.name, d.version))
            .collect();
        assert_eq!(deps, ["com.a:b@1.2", "com.p:bom@3", "g:n@1", "c:d@2"]);
    }
}
