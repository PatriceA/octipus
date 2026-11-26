//! `withoutOwnedTempCleanup` (src/tools/shell/owned-temp-cleanup.ts): in
//! inline `node -e` source, blank out the `fs.rmSync(dir, { recursive: true,
//! force: true })` of a `const dir = fs.mkdtempSync(…)` in a `finally` of
//! the same scope, so the destructive-command guard does not fire on a
//! probe cleaning up its own fresh temporary directory. Proven from syntax:
//! the source is parsed (oxc, serialised as `ESTree` like acorn's AST) and any
//! construct that could rebind `mkdtemp` or the cleanup keeps the source
//! unchanged, i.e. keeps the guard.
//!
//! Offsets are UTF-8 byte offsets of `source` (acorn's are UTF-16); both
//! index the string they slice, so the result is the same text.

use std::collections::{HashMap, HashSet};

use oxc_allocator::Allocator;
use oxc_parser::{ParseOptions, Parser};
use oxc_span::SourceType;
use serde_json::Value;

/// A node: a JSON object with a `type`.
fn node(v: Option<&Value>) -> Option<&Value> {
    v.filter(|v| v.as_object().is_some_and(|o| o.contains_key("type")))
}

fn ty(v: Option<&Value>) -> Option<&str> {
    node(v)?.get("type")?.as_str()
}

/// JavaScript's `String(x)` for the scalar fields the proof reads.
fn jstr(v: Option<&Value>) -> String {
    match v {
        None => "undefined".to_owned(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) => "null".to_owned(),
        Some(Value::Bool(b)) => b.to_string(),
        Some(Value::Number(n)) => n
            .as_f64()
            .map_or_else(|| n.to_string(), octipus_models::js::number_to_string),
        Some(Value::Array(_)) => String::new(),
        Some(Value::Object(_)) => "[object Object]".to_owned(),
    }
}

fn field<'a>(v: Option<&'a Value>, key: &str) -> Option<&'a Value> {
    node(v)?.get(key)
}

fn name_of(v: Option<&Value>) -> String {
    jstr(field(v, "name"))
}

fn identifier(v: Option<&Value>, name: &str) -> bool {
    ty(v) == Some("Identifier") && field(v, "name").and_then(Value::as_str) == Some(name)
}

fn truthy(v: Option<&Value>) -> bool {
    crate::truthy(v)
}

fn unawait(v: Option<&Value>) -> Option<&Value> {
    if ty(v) == Some("AwaitExpression") {
        node(field(v, "argument"))
    } else {
        node(v)
    }
}

fn offset(v: &Value, key: &str) -> usize {
    v.get(key)
        .and_then(Value::as_u64)
        .and_then(|n| usize::try_from(n).ok())
        .unwrap_or(0)
}

fn items(v: Option<&Value>) -> &[Value] {
    v.and_then(Value::as_array).map_or(&[], Vec::as_slice)
}

/// Node identity (acorn compares objects with `===`).
fn id(v: &Value) -> usize {
    std::ptr::from_ref(v) as usize
}

fn same(a: Option<&Value>, b: Option<&Value>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => id(a) == id(b),
        _ => false,
    }
}

struct Tree<'a> {
    nodes: Vec<&'a Value>,
    parents: HashMap<usize, &'a Value>,
}

impl<'a> Tree<'a> {
    fn visit(&mut self, n: &'a Value, parent: Option<&'a Value>) {
        self.nodes.push(n);
        if let Some(p) = parent {
            self.parents.insert(id(n), p);
        }
        if let Some(o) = n.as_object() {
            for value in o.values() {
                let children: &[Value] = value
                    .as_array()
                    .map_or(std::slice::from_ref(value), Vec::as_slice);
                for child in children {
                    if let Some(c) = node(Some(child)) {
                        self.visit(c, Some(n));
                    }
                }
            }
        }
    }

    fn parent(&self, n: Option<&Value>) -> Option<&'a Value> {
        n.and_then(|n| self.parents.get(&id(n)).copied())
    }

    fn scope(&self, n: &Value) -> Option<&'a Value> {
        let mut parent = self.parent(Some(n));
        while let Some(p) = parent {
            if matches!(ty(Some(p)), Some("Program" | "BlockStatement")) {
                return Some(p);
            }
            parent = self.parent(Some(p));
        }
        None
    }
}

const FS_MODULES: &[&str] = &["fs", "node:fs", "fs/promises", "node:fs/promises"];
const SAFE_MODULES: &[&str] = &[
    "fs",
    "node:fs",
    "fs/promises",
    "node:fs/promises",
    "os",
    "node:os",
    "path",
    "node:path",
];
const SAFE_FUNCTIONS: &[&str] = &[
    "mkdtemp",
    "mkdtempSync",
    "rm",
    "rmSync",
    "writeFile",
    "writeFileSync",
    "readFile",
    "readFileSync",
    "mkdir",
    "mkdirSync",
    "stat",
    "statSync",
    "lstat",
    "lstatSync",
    "readdir",
    "readdirSync",
    "existsSync",
    "join",
    "resolve",
    "tmpdir",
];
const REFUSED_TYPES: &[&str] = &[
    "AssignmentExpression",
    "UpdateExpression",
    "FunctionDeclaration",
    "FunctionExpression",
    "ArrowFunctionExpression",
    "ClassDeclaration",
    "ClassExpression",
    "ImportExpression",
    "NewExpression",
    "TaggedTemplateExpression",
    "WithStatement",
];

/// `withoutOwnedTempCleanup(source)`.
#[must_use]
pub fn without_owned_temp_cleanup(source: &str) -> String {
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, source, SourceType::mjs())
        .with_options(ParseOptions {
            // acorn keeps no ParenthesizedExpression nodes.
            preserve_parens: false,
            // acorn validates regular expression literals.
            parse_regular_expression: true,
            ..ParseOptions::default()
        })
        .parse();
    if parsed.fatal_error || !parsed.diagnostics.is_empty() {
        return source.to_owned(); // unparseable code keeps the guard
    }
    let Ok(root) = serde_json::from_str::<Value>(&parsed.program.to_estree_json(false, false))
    else {
        return source.to_owned();
    };
    ranges(&root).map_or_else(|| source.to_owned(), |r| splice(source, r))
}

fn splice(source: &str, ranges: Vec<(usize, usize)>) -> String {
    let mut seen = HashSet::new();
    let mut unique: Vec<(usize, usize)> = ranges.into_iter().filter(|r| seen.insert(*r)).collect();
    unique.sort_by_key(|r| std::cmp::Reverse(r.0));
    let mut out = source.to_owned();
    for (start, end) in unique {
        let end = end.min(out.len());
        // ponytail: overlapping ranges never occur for the shapes proven
        // above; if one ever lands mid-character, keep the guard instead.
        let (Some(head), Some(tail)) = (out.get(..start.min(end)), out.get(end..)) else {
            return source.to_owned();
        };
        out = format!("{head}void 0{tail}");
    }
    out
}

fn bind<'a>(v: &'a Value, list: &mut Vec<&'a Value>) {
    if !list.iter().any(|b| id(b) == id(v)) {
        list.push(v);
    }
}

/// Node's `add(local, imported?)`: a namespace, or a function by imported name.
fn add<'a>(
    local: Option<&'a Value>,
    imported: Option<String>,
    namespaces: &mut HashSet<String>,
    functions: &mut Vec<(String, String)>,
    binding_nodes: &mut Vec<&'a Value>,
) {
    let Some(local) = node(local).filter(|l| ty(Some(l)) == Some("Identifier")) else {
        return;
    };
    bind(local, binding_nodes);
    let name = name_of(Some(local));
    match imported {
        Some(imported) => match functions.iter_mut().find(|(k, _)| *k == name) {
            Some(entry) => entry.1 = imported,
            None => functions.push((name, imported)),
        },
        None => {
            namespaces.insert(name);
        }
    }
}

/// The cleanup call ranges to blank, or `None` when the proof fails.
#[allow(clippy::too_many_lines)]
fn ranges(root: &Value) -> Option<Vec<(usize, usize)>> {
    let mut tree = Tree {
        nodes: Vec::new(),
        parents: HashMap::new(),
    };
    tree.visit(root, None);
    let nodes = tree.nodes.clone();

    let mut safe_namespaces = HashSet::new();
    let mut safe_named = HashSet::new();
    let mut module_calls = HashSet::new();
    let mut declarations: HashSet<String> = HashSet::new();
    let mut register = |id: Option<&Value>, named: bool, declarations: &mut HashSet<String>| {
        let name = name_of(id);
        if ty(id) != Some("Identifier") || declarations.contains(&name) || name == "require" {
            return false;
        }
        declarations.insert(name.clone());
        if named {
            safe_named.insert(name)
        } else {
            safe_namespaces.insert(name)
        };
        true
    };
    for &n in &nodes {
        let t = ty(Some(n))?;
        if REFUSED_TYPES.contains(&t)
            || (t == "UnaryExpression"
                && n.get("operator").and_then(Value::as_str) == Some("delete"))
        {
            return None;
        }
        if t == "ImportDeclaration" {
            if !SAFE_MODULES.contains(&jstr(field(n.get("source"), "value")).as_str()) {
                return None;
            }
            for specifier in items(n.get("specifiers")) {
                let named = ty(Some(specifier)) == Some("ImportSpecifier");
                if named && !SAFE_FUNCTIONS.contains(&name_of(specifier.get("imported")).as_str()) {
                    return None;
                }
                if !register(specifier.get("local"), named, &mut declarations) {
                    return None;
                }
            }
        }
        if t != "VariableDeclarator" {
            continue;
        }
        if jstr(field(tree.parent(Some(n)), "kind")) != "const" {
            return None;
        }
        let init = node(n.get("init"));
        if ty(init) == Some("CallExpression") && identifier(field(init, "callee"), "require") {
            let args = items(field(init, "arguments"));
            if args.len() != 1
                || !SAFE_MODULES.contains(&jstr(field(args.first(), "value")).as_str())
            {
                return None;
            }
            module_calls.insert(id(init?));
            match ty(n.get("id")) {
                Some("Identifier") => {
                    if !register(n.get("id"), false, &mut declarations) {
                        return None;
                    }
                }
                Some("ObjectPattern") => {
                    for property in items(field(n.get("id"), "properties")) {
                        if ty(Some(property)) != Some("Property")
                            || truthy(property.get("computed"))
                            || !SAFE_FUNCTIONS.contains(&name_of(property.get("key")).as_str())
                            || !register(property.get("value"), true, &mut declarations)
                        {
                            return None;
                        }
                    }
                }
                _ => return None,
            }
        } else {
            let decl = n.get("id");
            let name = name_of(decl);
            if ty(decl) != Some("Identifier") || declarations.contains(&name) || name == "require" {
                return None;
            }
            declarations.insert(name);
        }
    }
    for &n in &nodes {
        let t = ty(Some(n));
        if t == Some("Identifier") && name_of(Some(n)) == "require" {
            let parent = tree.parent(Some(n));
            if !(ty(parent) == Some("CallExpression")
                && same(field(parent, "callee"), Some(n))
                && parent.is_some_and(|p| module_calls.contains(&id(p))))
            {
                return None;
            }
        }
        if t != Some("CallExpression") || module_calls.contains(&id(n)) {
            continue;
        }
        let callee = node(n.get("callee"));
        if ty(callee) == Some("Identifier") && safe_named.contains(&name_of(callee)) {
            continue;
        }
        if ty(callee) == Some("MemberExpression")
            && !truthy(field(callee, "computed"))
            && safe_namespaces.contains(&name_of(field(callee, "object")))
            && SAFE_FUNCTIONS.contains(&name_of(field(callee, "property")).as_str())
        {
            continue;
        }
        return None;
    }

    // The fs bindings: namespaces, and named functions by imported name.
    let mut namespaces: HashSet<String> = HashSet::new();
    let mut functions: Vec<(String, String)> = Vec::new();
    let mut binding_nodes: Vec<&Value> = Vec::new();
    for &n in &nodes {
        if ty(Some(n)) == Some("ImportDeclaration")
            && FS_MODULES.contains(&jstr(field(n.get("source"), "value")).as_str())
        {
            for specifier in items(n.get("specifiers")) {
                if ty(Some(specifier)) == Some("ImportSpecifier") {
                    let imported = name_of(specifier.get("imported"));
                    add(
                        specifier.get("local"),
                        Some(imported),
                        &mut namespaces,
                        &mut functions,
                        &mut binding_nodes,
                    );
                    if let Some(i) = node(specifier.get("imported")) {
                        bind(i, &mut binding_nodes);
                    }
                } else {
                    add(
                        specifier.get("local"),
                        None,
                        &mut namespaces,
                        &mut functions,
                        &mut binding_nodes,
                    );
                }
            }
        }
        let init = n.get("init");
        if ty(Some(n)) == Some("VariableDeclarator")
            && jstr(field(tree.parent(Some(n)), "kind")) == "const"
            && ty(init) == Some("CallExpression")
            && identifier(field(init, "callee"), "require")
            && FS_MODULES
                .contains(&jstr(field(items(field(init, "arguments")).first(), "value")).as_str())
        {
            match ty(n.get("id")) {
                Some("Identifier") => add(
                    n.get("id"),
                    None,
                    &mut namespaces,
                    &mut functions,
                    &mut binding_nodes,
                ),
                Some("ObjectPattern") => {
                    for property in items(field(n.get("id"), "properties")) {
                        if ty(Some(property)) == Some("Property")
                            && !truthy(property.get("computed"))
                        {
                            add(
                                property.get("value"),
                                Some(name_of(property.get("key"))),
                                &mut namespaces,
                                &mut functions,
                                &mut binding_nodes,
                            );
                            if let Some(k) = node(property.get("key")) {
                                bind(k, &mut binding_nodes);
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }
    let is_binding = |v: &Value| binding_nodes.iter().any(|b| id(b) == id(v));
    let member = |value: Option<&Value>, name: &str| {
        ty(value) == Some("MemberExpression")
            && !truthy(field(value, "computed"))
            && namespaces.contains(&name_of(field(value, "object")))
            && identifier(field(value, "property"), name)
    };
    let calls = |value: Option<&Value>, names: &[&str]| {
        let n = unawait(value);
        if ty(n) != Some("CallExpression") {
            return false;
        }
        let callee = field(n, "callee");
        names.iter().any(|name| {
            member(callee, name)
                || (ty(callee) == Some("Identifier")
                    && functions
                        .iter()
                        .any(|(k, v)| *k == name_of(callee) && v == name))
        })
    };

    // A copied or replaced namespace or function invalidates the proof.
    for &n in &nodes {
        if ty(Some(n)) != Some("Identifier") || is_binding(n) {
            continue;
        }
        let name = name_of(Some(n));
        let parent = tree.parent(Some(n));
        if namespaces.contains(&name) {
            let grand = tree.parent(parent);
            if !(ty(parent) == Some("MemberExpression")
                && same(field(parent, "object"), Some(n))
                && !truthy(field(parent, "computed"))
                && ty(grand) == Some("CallExpression")
                && same(field(grand, "callee"), parent))
            {
                return None;
            }
        }
        if functions.iter().any(|(k, _)| *k == name)
            && !(ty(parent) == Some("CallExpression") && same(field(parent, "callee"), Some(n)))
        {
            return None;
        }
    }

    let mut ranges: Vec<(usize, usize)> = Vec::new();
    for &declaration in nodes.iter().filter(|n| {
        ty(Some(n)) == Some("VariableDeclarator")
            && jstr(field(tree.parent(Some(n)), "kind")) == "const"
            && ty(n.get("id")) == Some("Identifier")
            && calls(n.get("init"), &["mkdtempSync", "mkdtemp"])
    }) {
        let name = name_of(declaration.get("id"));
        let declared = nodes
            .iter()
            .filter(|n| ty(Some(n)) == Some("VariableDeclarator") && identifier(n.get("id"), &name))
            .count();
        if declared != 1 {
            continue;
        }
        for &call in nodes
            .iter()
            .filter(|n| ty(Some(n)) == Some("CallExpression") && calls(Some(n), &["rmSync", "rm"]))
        {
            let args = items(call.get("arguments"));
            if !identifier(args.first(), &name)
                || args.len() != 2
                || ty(args.get(1)) != Some("ObjectExpression")
            {
                continue;
            }
            let properties = items(field(args.get(1), "properties"));
            let flag_true = |key: &str| {
                properties.iter().any(|p| {
                    ty(Some(p)) == Some("Property")
                        && !truthy(p.get("computed"))
                        && identifier(p.get("key"), key)
                        && field(p.get("value"), "value") == Some(&Value::Bool(true))
                })
            };
            if properties.len() != 2 || !(flag_true("recursive") && flag_true("force")) {
                continue;
            }
            let expression = match tree.parent(Some(call)) {
                Some(p) if ty(Some(p)) == Some("AwaitExpression") => p,
                _ => call,
            };
            let statement = tree.parent(Some(expression));
            let block = tree.parent(statement);
            let attempt = tree.parent(block);
            let same_scope = match (attempt.and_then(|a| tree.scope(a)), tree.scope(declaration)) {
                (Some(a), Some(d)) => id(a) == id(d),
                (None, None) => true,
                _ => false,
            };
            if ty(statement) == Some("ExpressionStatement")
                && ty(block) == Some("BlockStatement")
                && ty(attempt) == Some("TryStatement")
                && same(field(attempt, "finalizer"), block)
                && same_scope
                && offset(declaration, "end") < offset(call, "start")
            {
                ranges.push((offset(call, "start"), offset(call, "end")));
            }
        }
    }
    // Named cleanup bindings whose every use was proven above are hidden too.
    for (name, imported) in &functions {
        if imported != "rmSync" && imported != "rm" {
            continue;
        }
        let uses: Vec<&Value> = nodes
            .iter()
            .copied()
            .filter(|n| identifier(Some(n), name) && !is_binding(n))
            .collect();
        let covered = |n: &Value| {
            ranges
                .iter()
                .any(|&(s, e)| s <= offset(n, "start") && offset(n, "end") <= e)
        };
        if !uses.is_empty() && uses.iter().all(|n| covered(n)) {
            for binding in &binding_nodes {
                if identifier(Some(binding), name) || identifier(Some(binding), imported) {
                    ranges.push((offset(binding, "start"), offset(binding, "end")));
                }
            }
        }
    }
    Some(ranges)
}

#[cfg(test)]
mod tests {
    use super::without_owned_temp_cleanup;

    #[test]
    fn blanks_only_a_proven_cleanup() {
        let owned = "const fs=require('node:fs');const d=fs.mkdtempSync('/tmp/p-');try{}finally{fs.rmSync(d,{recursive:true,force:true})}";
        assert_eq!(
            without_owned_temp_cleanup(owned),
            "const fs=require('node:fs');const d=fs.mkdtempSync('/tmp/p-');try{}finally{void 0}"
        );
        let reassigned = "const fs=require('node:fs');fs.mkdtempSync=()=>'/x';const d=fs.mkdtempSync('/tmp/p-');try{}finally{fs.rmSync(d,{recursive:true,force:true})}";
        assert_eq!(without_owned_temp_cleanup(reassigned), reassigned);
        assert_eq!(without_owned_temp_cleanup("not js ("), "not js (");
    }
}
