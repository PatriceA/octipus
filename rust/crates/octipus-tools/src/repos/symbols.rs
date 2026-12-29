//! Per-repo symbol index (src/core/repos/symbols.ts): top-level
//! declarations plus one level of members, with file and line, parsed with
//! the tree-sitter grammars Node loads (same grammar versions).

use std::collections::BTreeSet;
use std::io::Read as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Component, Path};
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};
use tree_sitter::{Language, Node, ParseOptions, ParseState, Parser};

use super::scanner::run;

/// The time one repository gets: files that cannot be parsed do not count for
/// [`MAX_FILES`], and there may be many.
const INDEX_TIME: Duration = Duration::from_mins(5);
const MAX_FILES: usize = 2500;
const MAX_FILE_BYTES: u64 = 400_000;
const MAX_SYMBOLS: usize = 20_000;
const MAX_ENTRIES: usize = 100_000;

const SKIP_DIRS: [&str; 21] = [
    "node_modules",
    ".git",
    "dist",
    "build",
    "out",
    "target",
    "vendor",
    "coverage",
    ".next",
    ".nuxt",
    ".turbo",
    "__pycache__",
    ".venv",
    "venv",
    ".tox",
    ".mypy_cache",
    ".pytest_cache",
    "site-packages",
    ".cache",
    "tmp",
    ".idea",
];
const SKIP_VSCODE: &str = ".vscode";

/// `GrammarLanguage`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Lang {
    TypeScript,
    Tsx,
    JavaScript,
    Jsx,
    Python,
    Rust,
    Go,
    Java,
}

impl Lang {
    /// The language [`Self::name`] calls `name`.
    pub(super) fn named(name: &str) -> Option<Self> {
        [
            Self::TypeScript,
            Self::Tsx,
            Self::JavaScript,
            Self::Jsx,
            Self::Python,
            Self::Rust,
            Self::Go,
            Self::Java,
        ]
        .into_iter()
        .find(|l| l.name() == name)
    }

    pub(super) fn name(self) -> &'static str {
        match self {
            Self::TypeScript => "typescript",
            Self::Tsx => "tsx",
            Self::JavaScript => "javascript",
            Self::Jsx => "jsx",
            Self::Python => "python",
            Self::Rust => "rust",
            Self::Go => "go",
            Self::Java => "java",
        }
    }

    /// `GRAMMAR_FILES`: JavaScript parses with the TypeScript grammar, JSX
    /// with TSX.
    fn grammar(self) -> Language {
        match self {
            Self::TypeScript | Self::JavaScript => {
                tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into()
            }
            Self::Tsx | Self::Jsx => tree_sitter_typescript::LANGUAGE_TSX.into(),
            Self::Python => tree_sitter_python::LANGUAGE.into(),
            Self::Rust => tree_sitter_rust::LANGUAGE.into(),
            Self::Go => tree_sitter_go::LANGUAGE.into(),
            Self::Java => tree_sitter_java::LANGUAGE.into(),
        }
    }
}

/// `extname(path).toLowerCase()`: the last dot of the base name, not a
/// leading one.
fn extname(path: &str) -> String {
    let base = path.rsplit('/').next().unwrap_or(path);
    match base.rfind('.') {
        Some(i) if i > 0 => base[i..].to_lowercase(),
        _ => String::new(),
    }
}

/// `languageForFile`.
#[must_use]
pub fn language_for_file(path: &str) -> Option<Lang> {
    if path.ends_with(".d.ts") {
        return Some(Lang::TypeScript);
    }
    Some(match extname(path).as_str() {
        ".ts" | ".mts" | ".cts" => Lang::TypeScript,
        ".tsx" => Lang::Tsx,
        ".js" | ".mjs" | ".cjs" => Lang::JavaScript,
        ".jsx" => Lang::Jsx,
        ".py" => Lang::Python,
        ".rs" => Lang::Rust,
        ".go" => Lang::Go,
        ".java" => Lang::Java,
        _ => return None,
    })
}

/// `CodeSymbol`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodeSymbol {
    pub name: String,
    pub kind: &'static str,
    pub line: usize,
    pub exported: Option<bool>,
}

impl CodeSymbol {
    pub(super) fn to_json(&self) -> Value {
        let mut m = Map::new();
        m.insert("name".into(), Value::from(self.name.as_str()));
        m.insert("kind".into(), Value::from(self.kind));
        m.insert("line".into(), Value::from(self.line));
        if let Some(e) = self.exported {
            m.insert("exported".into(), Value::Bool(e));
        }
        Value::Object(m)
    }
}

struct Ex<'s> {
    src: &'s [u8],
    out: Vec<CodeSymbol>,
}

impl<'s> Ex<'s> {
    fn text(&self, node: Node<'_>) -> &'s str {
        node.utf8_text(self.src).unwrap_or_default()
    }

    /// `nameOf`: the trimmed text of a field, `None` when empty.
    fn name_of(&self, node: Node<'_>, field: &str) -> Option<String> {
        let t = self.text(node.child_by_field_name(field)?).trim();
        (!t.is_empty()).then(|| t.to_owned())
    }

    fn push(
        &mut self,
        name: Option<String>,
        kind: &'static str,
        node: Node<'_>,
        exported: Option<bool>,
    ) {
        if let Some(name) = name {
            self.out.push(CodeSymbol {
                name,
                kind,
                line: node.start_position().row + 1,
                exported,
            });
        }
    }

    /// `members`: a body's members named `Owner.member`.
    fn members(
        &mut self,
        owner: &str,
        body: Option<Node<'_>>,
        types: &[&str],
        kind: &'static str,
        exported: Option<bool>,
    ) {
        let Some(body) = body else { return };
        let mut cursor = body.walk();
        for child in body.named_children(&mut cursor) {
            if !types.contains(&child.kind()) {
                continue;
            }
            let name = self.name_of(child, "name");
            let mut c2 = child.walk();
            let private = name.as_ref().is_some_and(|n| n.starts_with('#'))
                || child.named_children(&mut c2).any(|n| {
                    n.kind() == "accessibility_modifier"
                        && matches!(self.text(n), "private" | "protected")
                });
            let exported = if private { Some(false) } else { exported };
            self.push(name.map(|n| format!("{owner}.{n}")), kind, child, exported);
        }
    }
}

fn named_children(node: Node<'_>) -> Vec<Node<'_>> {
    let mut cursor = node.walk();
    node.named_children(&mut cursor).collect()
}

const TS_MEMBERS: [&str; 3] = [
    "method_definition",
    "method_signature",
    "abstract_method_signature",
];

// The visitor is nested as in Node, after the export scan it reads.
#[allow(clippy::items_after_statements)]
fn extract_ts(ex: &mut Ex<'_>, root: Node<'_>) {
    let mut named_exports = std::collections::HashSet::new();
    for node in named_children(root) {
        if node.kind() != "export_statement" || node.child_by_field_name("source").is_some() {
            continue;
        }
        if let Some(clause) = named_children(node)
            .into_iter()
            .find(|c| c.kind() == "export_clause")
        {
            for spec in named_children(clause) {
                if let Some(n) = ex.name_of(spec, "name") {
                    named_exports.insert(n);
                }
            }
        }
    }
    fn visit(
        ex: &mut Ex<'_>,
        node: Node<'_>,
        exported: bool,
        named: &std::collections::HashSet<String>,
    ) {
        let exported = exported || named.contains(&ex.name_of(node, "name").unwrap_or_default());
        match node.kind() {
            "export_statement" => {
                if let Some(decl) = node.child_by_field_name("declaration") {
                    visit(ex, decl, true, named);
                }
            }
            "ambient_declaration" => {
                for child in named_children(node) {
                    visit(ex, child, exported, named);
                }
            }
            "function_signature" | "function_declaration" | "generator_function_declaration" => {
                let n = ex.name_of(node, "name");
                ex.push(n, "function", node, Some(exported));
            }
            k @ ("class_declaration" | "abstract_class_declaration" | "interface_declaration") => {
                let n = ex.name_of(node, "name");
                let kind = if k == "interface_declaration" {
                    "interface"
                } else {
                    "class"
                };
                ex.push(n.clone(), kind, node, Some(exported));
                if let Some(n) = n {
                    ex.members(
                        &n,
                        node.child_by_field_name("body"),
                        &TS_MEMBERS,
                        "method",
                        Some(exported),
                    );
                }
            }
            "type_alias_declaration" => {
                let n = ex.name_of(node, "name");
                ex.push(n, "type", node, Some(exported));
            }
            "enum_declaration" => {
                let n = ex.name_of(node, "name");
                ex.push(n, "enum", node, Some(exported));
            }
            "lexical_declaration" | "variable_declaration" => {
                for decl in named_children(node) {
                    if decl.kind() != "variable_declarator" {
                        continue;
                    }
                    let is_fn = decl.child_by_field_name("value").is_some_and(|v| {
                        matches!(
                            v.kind(),
                            "arrow_function" | "function_expression" | "function"
                        )
                    });
                    let n = ex.name_of(decl, "name");
                    let e = exported || named.contains(&n.clone().unwrap_or_default());
                    ex.push(
                        n,
                        if is_fn { "function" } else { "constant" },
                        decl,
                        Some(e),
                    );
                }
            }
            "module" | "internal_module" => {
                let n = ex.name_of(node, "name");
                ex.push(n, "module", node, Some(exported));
            }
            _ => {}
        }
    }
    for child in named_children(root) {
        visit(ex, child, false, &named_exports);
    }
}

fn extract_python(ex: &mut Ex<'_>, root: Node<'_>) {
    fn visit(ex: &mut Ex<'_>, node: Node<'_>, owner: Option<&str>) {
        let inner = if node.kind() == "decorated_definition" {
            node.child_by_field_name("definition")
        } else {
            Some(node)
        };
        let Some(inner) = inner else { return };
        let public = |n: &Option<String>| n.as_ref().map(|n| !n.starts_with('_'));
        if inner.kind() == "function_definition" {
            let name = ex.name_of(inner, "name");
            let e = public(&name);
            let full = name.map(|n| owner.map_or(n.clone(), |o| format!("{o}.{n}")));
            ex.push(
                full,
                if owner.is_some() {
                    "method"
                } else {
                    "function"
                },
                inner,
                e,
            );
        } else if inner.kind() == "class_definition" {
            let name = ex.name_of(inner, "name");
            let e = public(&name);
            ex.push(name.clone(), "class", inner, e);
            if let (Some(name), Some(body)) = (name, inner.child_by_field_name("body")) {
                for m in named_children(body) {
                    visit(ex, m, Some(&name));
                }
            }
        }
    }
    for child in named_children(root) {
        visit(ex, child, None);
    }
}

fn go_exported(name: Option<&String>) -> Option<bool> {
    name.map(|n| n.starts_with(|c: char| c.is_ascii_uppercase()))
}

fn extract_go(ex: &mut Ex<'_>, root: Node<'_>) {
    for node in named_children(root) {
        match node.kind() {
            "function_declaration" => {
                let n = ex.name_of(node, "name");
                let e = go_exported(n.as_ref());
                ex.push(n, "function", node, e);
            }
            "method_declaration" => {
                let n = ex.name_of(node, "name");
                let e = go_exported(n.as_ref());
                let receiver = node.child_by_field_name("receiver");
                let owner = receiver.map_or_else(String::new, |r| {
                    let recv: String = ex
                        .text(r)
                        .chars()
                        .filter(|c| !matches!(c, '(' | ')' | '*') && !c.is_whitespace())
                        .collect();
                    let recv_type = if recv.contains(',') {
                        recv.split(',').next().unwrap_or_default().to_owned()
                    } else {
                        strip_receiver_name(&recv)
                    };
                    named_children(r)
                        .first()
                        .and_then(|p| p.child_by_field_name("type"))
                        .map_or(recv_type, |t| {
                            let t = ex.text(t);
                            t.strip_prefix('*').unwrap_or(t).to_owned()
                        })
                });
                let full = n.map(|n| {
                    if owner.is_empty() {
                        n
                    } else {
                        format!("{owner}.{n}")
                    }
                });
                ex.push(full, "method", node, e);
            }
            "type_declaration" => {
                for spec in named_children(node) {
                    if !matches!(spec.kind(), "type_spec" | "type_alias") {
                        continue;
                    }
                    let n = ex.name_of(spec, "name");
                    let kind = match spec.child_by_field_name("type").map(|t| t.kind()) {
                        Some("struct_type") => "struct",
                        Some("interface_type") => "interface",
                        _ => "type",
                    };
                    let e = go_exported(n.as_ref());
                    ex.push(n, kind, spec, e);
                }
            }
            _ => {}
        }
    }
}

/// `.replace(/^[a-zA-Z_]\w*(?=[A-Z])/, '')`: a receiver name glued to its
/// type (`sServer` → `Server`); the greedy `\w*` backtracks to the last
/// uppercase letter.
fn strip_receiver_name(recv: &str) -> String {
    let b = recv.as_bytes();
    if b.is_empty() || !(b[0].is_ascii_alphabetic() || b[0] == b'_') {
        return recv.to_owned();
    }
    let word_end = b
        .iter()
        .position(|c| !(c.is_ascii_alphanumeric() || *c == b'_'))
        .unwrap_or(b.len());
    // The longest match end e in 1..=word_end with b[e] uppercase.
    match (1..=word_end)
        .rev()
        .find(|&e| b.get(e).is_some_and(u8::is_ascii_uppercase))
    {
        Some(e) => recv[e..].to_owned(),
        None => recv.to_owned(),
    }
}

fn extract_rust(ex: &mut Ex<'_>, root: Node<'_>) {
    // `rustPublic`: always a boolean; `Option` as `exported` takes it.
    #[allow(clippy::unnecessary_wraps)]
    fn public(node: Node<'_>) -> Option<bool> {
        Some(
            named_children(node)
                .iter()
                .any(|c| c.kind() == "visibility_modifier"),
        )
    }
    fn visit(ex: &mut Ex<'_>, node: Node<'_>, owner: Option<&str>, member: bool) {
        match node.kind() {
            "function_item" | "function_signature_item" => {
                let n = ex
                    .name_of(node, "name")
                    .map(|n| owner.map_or(n.clone(), |o| format!("{o}.{n}")));
                ex.push(
                    n,
                    if member { "method" } else { "function" },
                    node,
                    public(node),
                );
            }
            k @ ("struct_item" | "enum_item" | "type_item" | "const_item" | "static_item") => {
                let kind = match k {
                    "struct_item" => "struct",
                    "enum_item" => "enum",
                    "type_item" => "type",
                    _ => "constant",
                };
                let n = ex.name_of(node, "name");
                ex.push(n, kind, node, public(node));
            }
            "trait_item" => {
                let n = ex.name_of(node, "name");
                ex.push(n.clone(), "trait", node, public(node));
                if let (Some(n), Some(body)) = (n, node.child_by_field_name("body")) {
                    for m in named_children(body) {
                        visit(ex, m, Some(&n), true);
                    }
                }
            }
            "impl_item" => {
                let ty = node
                    .child_by_field_name("type")
                    .map(|t| ex.text(t).to_owned());
                if let (Some(ty), Some(body)) = (
                    ty.filter(|t| !t.is_empty()),
                    node.child_by_field_name("body"),
                ) {
                    for m in named_children(body) {
                        visit(ex, m, Some(&ty), true);
                    }
                }
            }
            "mod_item" => {
                let n = ex.name_of(node, "name");
                ex.push(n.clone(), "module", node, public(node));
                if let (Some(n), Some(body)) = (n, node.child_by_field_name("body")) {
                    for m in named_children(body) {
                        visit(ex, m, Some(&n), false);
                    }
                }
            }
            _ => {}
        }
    }
    for child in named_children(root) {
        visit(ex, child, None, false);
    }
}

const JAVA_TYPES: [&str; 5] = [
    "class_declaration",
    "interface_declaration",
    "enum_declaration",
    "record_declaration",
    "annotation_type_declaration",
];

/// `javaPublic`: the modifier tokens, never annotation arguments. Always a
/// boolean; `Option` as the symbol's `exported` takes it.
#[allow(clippy::unnecessary_wraps)]
fn java_public(node: Node<'_>, implicit: bool) -> Option<bool> {
    let modifiers: Vec<&str> = named_children(node)
        .into_iter()
        .find(|c| c.kind() == "modifiers")
        .map(|m| {
            (0..m.child_count())
                .filter_map(|i| m.child(i).map(|c| c.kind()))
                .collect()
        })
        .unwrap_or_default();
    if modifiers.contains(&"private") || modifiers.contains(&"protected") {
        return Some(false);
    }
    Some(modifiers.contains(&"public") || implicit)
}

fn extract_java(ex: &mut Ex<'_>, root: Node<'_>) {
    fn visit(ex: &mut Ex<'_>, node: Node<'_>, owner: Option<&str>, owner_interface: bool) {
        let k = node.kind();
        let qualify = |n: String| owner.map_or(n.clone(), |o| format!("{o}.{n}"));
        if JAVA_TYPES.contains(&k) {
            let is_interface = matches!(k, "interface_declaration" | "annotation_type_declaration");
            let kind = if is_interface {
                "interface"
            } else if k == "enum_declaration" {
                "enum"
            } else {
                "class"
            };
            let full = ex.name_of(node, "name").map(qualify);
            ex.push(full.clone(), kind, node, java_public(node, owner_interface));
            if let (Some(full), Some(body)) = (full, node.child_by_field_name("body")) {
                for m in named_children(body) {
                    visit(ex, m, Some(&full), is_interface);
                }
            }
        } else if k == "enum_body_declarations" {
            for m in named_children(node) {
                visit(ex, m, owner, false);
            }
        } else if let Some(o) = owner
            && matches!(
                k,
                "method_declaration"
                    | "constructor_declaration"
                    | "compact_constructor_declaration"
                    | "annotation_type_element_declaration"
            )
        {
            let n = ex.name_of(node, "name").map(|n| format!("{o}.{n}"));
            ex.push(n, "method", node, java_public(node, owner_interface));
        } else if let Some(o) = owner
            && k == "enum_constant"
        {
            let full = ex.name_of(node, "name").map(|n| format!("{o}.{n}"));
            ex.push(full.clone(), "constant", node, Some(true));
            if let (Some(full), Some(body)) = (full, node.child_by_field_name("body")) {
                for m in named_children(body) {
                    visit(ex, m, Some(&full), false);
                }
            }
        } else if let Some(o) = owner
            && k == "constant_declaration"
        {
            for decl in named_children(node) {
                if decl.kind() == "variable_declarator" {
                    let n = ex.name_of(decl, "name").map(|n| format!("{o}.{n}"));
                    ex.push(n, "constant", decl, java_public(node, owner_interface));
                }
            }
        }
    }
    for child in named_children(root) {
        visit(ex, child, None, false);
    }
}

/// Code nested thousands deep, which nobody writes, takes the parser minutes.
const PARSE_TIME: Duration = Duration::from_secs(1);

/// The most brackets open at once in a file that is read. At the end of a file
/// the parser compares all readings of the open ones in one step, which no
/// [`PARSE_TIME`] ends: 20,000 took it over a minute.
const MAX_OPEN: usize = 1_000;

fn many_open(source: &str) -> bool {
    let mut open = Vec::new();
    source.bytes().any(|b| {
        let start = match b {
            b'(' | b'[' | b'{' | b'<' => {
                open.push(b);
                return open.len() > MAX_OPEN;
            }
            b')' => b'(',
            b']' => b'[',
            b'}' => b'{',
            // `a < b` opens nothing, which shows at the end of what it is in.
            b';' => {
                while open.last() == Some(&b'<') {
                    open.pop();
                }
                return false;
            }
            b'>' if open.last() == Some(&b'<') => b'<',
            _ => return false,
        };
        if let Some(at) = open.iter().rposition(|o| *o == start) {
            open.truncate(at);
        }
        false
    })
}

/// The deepest syntax tree read: the visitors below call themselves per level,
/// and a Java name holds those of all classes around it.
const MAX_DEPTH: u32 = 2_000;

fn shallow(root: Node<'_>) -> bool {
    let mut cursor = root.walk();
    loop {
        if cursor.depth() > MAX_DEPTH {
            return false;
        }
        if cursor.goto_first_child() || cursor.goto_next_sibling() {
            continue;
        }
        loop {
            if !cursor.goto_parent() {
                return true;
            }
            if cursor.goto_next_sibling() {
                break;
            }
        }
    }
}

/// `extractSymbols`: `None` when the source does not parse to a tree in time.
/// It can take minutes all the same: [`super::symbol_reader`] ends it.
#[must_use]
pub fn extract_symbols(source: &str, lang: Lang) -> Option<Vec<CodeSymbol>> {
    if many_open(source) {
        return None;
    }
    let mut parser = Parser::new();
    parser.set_language(&lang.grammar()).ok()?;
    let end = Instant::now() + PARSE_TIME;
    let mut late = |_: &ParseState| Instant::now() > end;
    let bytes = source.as_bytes();
    let tree = parser.parse_with_options(
        &mut |at, _| bytes.get(at..).unwrap_or_default(),
        None,
        Some(ParseOptions::new().progress_callback(&mut late)),
    )?;
    if !shallow(tree.root_node()) {
        return None;
    }
    let mut ex = Ex {
        src: source.as_bytes(),
        out: Vec::new(),
    };
    let root = tree.root_node();
    match lang {
        Lang::TypeScript | Lang::Tsx | Lang::JavaScript | Lang::Jsx => extract_ts(&mut ex, root),
        Lang::Python => extract_python(&mut ex, root),
        Lang::Go => extract_go(&mut ex, root),
        Lang::Rust => extract_rust(&mut ex, root),
        Lang::Java => extract_java(&mut ex, root),
    }
    Some(ex.out)
}

/// `sourceCandidates`: git's view of the tree (tracked and untracked, ignore
/// rules applied); a directory outside any work tree gets a throwaway bare
/// repository as its git dir.
fn source_candidates(root: &Path) -> Option<Vec<String>> {
    let config = ["-c", "core.untrackedCache=false"];
    let git = |args: &[&str]| {
        let mut cmd = octipus_agent::repo_git::command(root, args)
            .inspect_err(|why| tracing::warn!(%why, "The repository is not read with git"))
            .ok()?;
        run(&mut cmd.command, Duration::from_secs(5), 8 * 1024 * 1024)
    };
    let mut scratch = None;
    let mut args: Vec<String> = config.iter().map(|s| (*s).to_owned()).collect();
    let mut probe = args.clone();
    probe.extend(["rev-parse".into(), "--show-toplevel".into()]);
    if git(&probe.iter().map(String::as_str).collect::<Vec<_>>()).is_none() {
        let dir = tempfile::Builder::new()
            .prefix("octipus-symbol-git-")
            .tempdir()
            .ok()?;
        let path = dir.path().to_string_lossy().into_owned();
        git(&["init", "--bare", "--quiet", &path])?;
        args.push(format!("--git-dir={path}"));
        args.push(format!("--work-tree={}", root.to_string_lossy()));
        scratch = Some(dir);
    }
    args.extend(
        [
            "ls-files",
            "--cached",
            "--others",
            "--exclude-standard",
            "--deduplicate",
            "-z",
            "--",
            ".",
        ]
        .map(str::to_owned),
    );
    let out = git(&args.iter().map(String::as_str).collect::<Vec<_>>());
    drop(scratch);
    let text = String::from_utf8_lossy(&out?).into_owned();
    Some(
        text.split('\0')
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect(),
    )
}

/// Read a repository's curated guide with the scanner's regular-file,
/// symlink, root, and size checks.
#[must_use]
pub fn agents_guide(root: &Path) -> Option<String> {
    let root = root.canonicalize().ok()?;
    read_source(&root, "AGENTS.md").ok()
}

/// Reads one candidate: no symlink component, inside the root, a regular
/// file, at most [`MAX_FILE_BYTES`]. `Err(true)` = too large, `Err(false)` =
/// unreadable.
fn read_source(root: &Path, rel: &str) -> Result<String, bool> {
    let mut component = root.to_path_buf();
    for part in rel.split('/') {
        component.push(part);
        if std::fs::symlink_metadata(&component)
            .map_err(|_| false)?
            .file_type()
            .is_symlink()
        {
            return Err(false);
        }
    }
    let resolved = std::fs::canonicalize(&component).map_err(|_| false)?;
    if !resolved.starts_with(root) {
        return Err(false);
    }
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&component)
        .map_err(|_| false)?;
    let meta = file.metadata().map_err(|_| false)?;
    if !meta.is_file() {
        return Err(false);
    }
    if meta.len() > MAX_FILE_BYTES {
        return Err(true);
    }
    let mut bytes = Vec::new();
    (&mut file)
        .take(MAX_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| false)?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err(true);
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// `indexRepoSymbols`: the bounded snapshot stored in
/// `workspace_repos.symbol_index`; `None` when no code can be read right now,
/// which says nothing about the repository.
#[must_use]
// The steps of Node's loop, in its order.
#[allow(clippy::too_many_lines)]
pub fn index_repo_symbols(repo_root: &str) -> Option<Value> {
    let indexed_at = || {
        chrono::Utc::now()
            .format("%Y-%m-%dT%H:%M:%S%.3fZ")
            .to_string()
    };
    let candidates = std::fs::canonicalize(repo_root)
        .ok()
        .and_then(|root| source_candidates(&root).map(|c| (root, c)));
    let Some((root, candidates)) = candidates else {
        return Some(json!({
            "version": 1, "indexedAt": indexed_at(), "files": [], "fileCount": 0, "symbolCount": 0,
            "truncated": true, "skippedLanguages": [], "skippedFiles": 0, "unsupportedExtensions": [],
            "warnings": ["Source enumeration unavailable: check repository access and Git installation; no complete index was produced."],
        }));
    };
    let mut files: Vec<Value> = Vec::new();
    // ponytail: every grammar is compiled in, so no language is ever skipped
    // for a missing grammar; the field stays for the stored shape.
    let skipped_languages: Vec<Lang> = Vec::new();
    let mut unsupported: BTreeSet<String> = BTreeSet::new();
    let mut warnings: Vec<&str> = Vec::new();
    let warn = |w: &'static str, warnings: &mut Vec<&str>| {
        if !warnings.contains(&w) {
            warnings.push(w);
        }
    };
    let (mut file_count, mut symbol_count, mut skipped_files) = (0usize, 0usize, 0usize);
    let mut truncated = false;
    let mut reader = super::symbol_reader::Reader::new();
    let start = Instant::now();
    for (inspected, path) in candidates.iter().enumerate() {
        if inspected >= MAX_ENTRIES || start.elapsed() > INDEX_TIME {
            truncated = true;
            break;
        }
        let parts: Vec<&str> = path.split('/').collect();
        if Path::new(path).is_absolute() || parts.contains(&"..") {
            skipped_files += 1;
            warn("Unsafe source paths were skipped.", &mut warnings);
            continue;
        }
        if parts
            .iter()
            .any(|p| p.starts_with('.') || SKIP_DIRS.contains(p) || *p == SKIP_VSCODE)
        {
            continue;
        }
        let Some(lang) = language_for_file(path) else {
            let ext = extname(path);
            if !ext.is_empty() && unsupported.len() < 32 {
                unsupported.insert(ext);
            }
            continue;
        };
        if file_count >= MAX_FILES || symbol_count >= MAX_SYMBOLS {
            truncated = true;
            break;
        }
        if skipped_languages.contains(&lang) {
            skipped_files += 1;
            continue;
        }
        let source = match read_source(&root, path) {
            Ok(s) => s,
            Err(true) => {
                truncated = true;
                skipped_files += 1;
                continue;
            }
            Err(false) => {
                skipped_files += 1;
                warn(
                    "Unreadable, missing, or symlink source files were skipped.",
                    &mut warnings,
                );
                continue;
            }
        };
        let read = reader
            .symbols(&source, lang)
            .inspect_err(|err| tracing::warn!(%err, "The program that reads code did not start"));
        let Some(mut symbols) = read.ok()? else {
            skipped_files += 1;
            warn("Some source files could not be parsed.", &mut warnings);
            continue;
        };
        file_count += 1;
        if symbols.is_empty() {
            continue;
        }
        let capacity = MAX_SYMBOLS.saturating_sub(symbol_count);
        if symbols.len() > capacity {
            truncated = true;
        }
        symbols.truncate(capacity);
        symbol_count += symbols.len();
        let rel: String = Path::new(path)
            .components()
            .filter(|c| !matches!(c, Component::CurDir))
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join("/");
        files.push(json!({ "path": rel, "language": lang.name(), "symbols": symbols }));
    }
    // JS `sort()` of the extensions: UTF-16 order (ASCII here: byte order).
    let unsupported: Vec<String> = unsupported.into_iter().collect();
    Some(json!({
        "version": 1, "indexedAt": indexed_at(), "files": files, "fileCount": file_count,
        "symbolCount": symbol_count, "truncated": truncated,
        "skippedLanguages": skipped_languages.iter().map(|l| l.name()).collect::<Vec<_>>(),
        "skippedFiles": skipped_files, "unsupportedExtensions": unsupported, "warnings": warnings,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(src: &str, lang: Lang) -> Vec<(String, &'static str, usize, Option<bool>)> {
        extract_symbols(src, lang)
            .unwrap()
            .into_iter()
            .map(|s| (s.name, s.kind, s.line, s.exported))
            .collect()
    }

    #[test]
    fn typescript_exports_and_members() {
        let got = names(
            "export class A { m() {} private p() {} }\nconst f = () => 1;\nlet x = 2;\nexport { x };\ninterface I { s(): void }\n",
            Lang::TypeScript,
        );
        assert_eq!(
            got,
            [
                ("A".into(), "class", 1, Some(true)),
                ("A.m".into(), "method", 1, Some(true)),
                ("A.p".into(), "method", 1, Some(false)),
                ("f".into(), "function", 2, Some(false)),
                ("x".into(), "constant", 3, Some(true)),
                ("I".into(), "interface", 5, Some(false)),
                ("I.s".into(), "method", 5, Some(false)),
            ]
        );
    }

    #[test]
    fn python_go_rust_java() {
        assert_eq!(
            names(
                "class C:\n  def m(self): pass\ndef _h(): pass\n",
                Lang::Python
            ),
            [
                ("C".into(), "class", 1, Some(true)),
                ("C.m".into(), "method", 2, Some(true)),
                ("_h".into(), "function", 3, Some(false))
            ]
        );
        assert_eq!(
            names(
                "package p\ntype S struct{}\nfunc (s *S) Run() {}\nfunc helper() {}\n",
                Lang::Go
            ),
            [
                ("S".into(), "struct", 2, Some(true)),
                ("S.Run".into(), "method", 3, Some(true)),
                ("helper".into(), "function", 4, Some(false))
            ]
        );
        assert_eq!(
            names(
                "pub struct S;\nimpl S { fn a(&self) {} }\nmod m { pub fn b() {} }\n",
                Lang::Rust
            ),
            [
                ("S".into(), "struct", 1, Some(true)),
                ("S.a".into(), "method", 2, Some(false)),
                ("m".into(), "module", 3, Some(false)),
                ("m.b".into(), "function", 3, Some(true))
            ]
        );
        assert_eq!(
            names(
                "public class A { private void p() {} public A() {} enum E { X; void f() {} } }\n",
                Lang::Java
            ),
            [
                ("A".into(), "class", 1, Some(true)),
                ("A.p".into(), "method", 1, Some(false)),
                ("A.A".into(), "method", 1, Some(true)),
                ("A.E".into(), "enum", 1, Some(false)),
                ("A.E.X".into(), "constant", 1, Some(true)),
                ("A.E.f".into(), "method", 1, Some(false)),
            ]
        );
        assert_eq!(strip_receiver_name("sServer"), "Server");
        assert_eq!(language_for_file("a/b.D.TS"), Some(Lang::TypeScript));
        assert_eq!(language_for_file(".bashrc"), None);
    }

    #[test]
    fn indexes_a_plain_directory() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.ts"), "export function f() {}\n").unwrap();
        std::fs::write(dir.path().join("b.txt"), "x").unwrap();
        let idx = index_repo_symbols(&dir.path().to_string_lossy()).unwrap();
        assert_eq!(idx["fileCount"], 1);
        assert_eq!(idx["files"][0]["symbols"][0]["name"], "f");
        assert_eq!(idx["unsupportedExtensions"], json!([".txt"]));
    }
}
