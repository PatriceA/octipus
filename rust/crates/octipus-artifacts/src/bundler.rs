//! `buildAndStoreBundle` (src/core/artifacts/bundler.ts): a live artifact's
//! script built to `<root>/<artifact>/<version>/bundle.js`, whose SHA-256 the
//! embed pins in its CSP.
//!
//! Node builds with esbuild 0.28 (`bundle`, `format: 'iife'`, `minify`). No
//! import is allowed ([`validate_user_bundle`]), so the "bundle" is the one
//! entry: here it is wrapped in an arrow IIFE, as esbuild wraps it, and
//! minified with oxc (compress + mangle). Accepted deviation (user decision
//! 2026-12-13, item 5d1366fd): the output bytes, and so the SHA-256, differ
//! from esbuild's, and so does a build error's text after `bundler: build
//! failed: `. The entry keeps esbuild's ES-module and `CommonJS` semantics
//! (see [`entry_body`]).

use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use oxc_allocator::Allocator;
use oxc_ast::ast::{ClassBody, ExportDefaultDeclarationKind, Function, Statement, ThisExpression};
use oxc_ast_visit::Visit;
use oxc_codegen::{Codegen, CodegenOptions};
use oxc_minifier::{Minifier, MinifierOptions};
use oxc_parser::{ParseOptions, Parser};
use oxc_semantic::{ScopeFlags, SemanticBuilder};
use oxc_span::{GetSpan, SourceType, Span};
use sha2::{Digest, Sha256};

use crate::version_writer::bundle_file_path;

/// `BundleResult`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BundleResult {
    pub sha256_hex: String,
    pub bytes: usize,
    pub path: PathBuf,
}

/// `IMPORT_PATTERNS`: `import 'x'`, `import x from 'x'`, `import('x')`,
/// `require('x')`, each capturing the specifier.
static IMPORT_PATTERNS: LazyLock<[regress::Regex; 3]> = LazyLock::new(|| {
    [
        crate::js_regex(
            r#"\bimport\s+(?:[^'";]+?\s+from\s+)?['"]([^'"]+)['"]"#,
            false,
        ),
        crate::js_regex(r#"\bimport\s*\(\s*['"]([^'"]+)['"]"#, false),
        crate::js_regex(r#"\brequire\s*\(\s*['"]([^'"]+)['"]"#, false),
    ]
});

/// `validateUserBundle`: the allow-list of import specifiers is empty (V1),
/// so any import names the first one found, pattern by pattern.
///
/// # Errors
/// `bundler: import not allowed: <spec>`.
pub fn validate_user_bundle(source: &str) -> Result<(), String> {
    for re in IMPORT_PATTERNS.iter() {
        if let Some(spec) = re
            .find_iter(source)
            .find_map(|m| m.group(1).map(|g| &source[g]))
        {
            return Err(format!("bundler: import not allowed: {spec}"));
        }
    }
    Ok(())
}

/// The minified IIFE of `source`.
///
/// # Errors
/// `bundler: build failed: <parser diagnostics>`.
pub fn build(source: &str) -> Result<String, String> {
    validate_user_bundle(source)?;
    let entry = entry_body(source)?;
    // The newline keeps a trailing `//` comment from swallowing the closer.
    let wrapped = if entry.commonjs {
        // esbuild's `__commonJS` wrapper: `module`, `exports` and `this` bound.
        format!(
            "((module)=>((exports,module)=>{{\n{}\n}})(module.exports,module))({{exports:{{}}}});",
            entry.body
        )
    } else {
        format!("(()=>{{\n{}\n}})();", entry.body)
    };
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, &wrapped, SourceType::cjs()).parse();
    if parsed.diagnostics.has_errors() {
        return Err(build_failed(&parsed));
    }
    let mut program = parsed.program;
    let minified = Minifier::new(MinifierOptions::default()).minify(&allocator, &mut program);
    let code = Codegen::new()
        .with_options(CodegenOptions::minify())
        .with_scoping(minified.scoping)
        .build(&program)
        .code;
    // esbuild ends its output with a newline.
    Ok(format!("{code}\n"))
}

fn build_failed(parsed: &oxc_parser::ParserReturn<'_>) -> String {
    let messages = parsed
        .diagnostics
        .errors()
        .map(|e| e.message.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    tracing::error!(messages, "artifact.bundle.failed");
    format!("bundler: build failed: {messages}")
}

/// The entry as the IIFE's body, and whether it needs the `CommonJS` wrapper.
struct Entry {
    body: String,
    commonjs: bool,
}

/// esbuild's entry semantics, from the entry's own parse: with `import` or
/// `export` it is an ES module, whose exports an IIFE drops and whose
/// top-level `this` is `undefined`; without, a script that references a free
/// `module` or `exports`, or a top-level `this`, is `CommonJS` (`this` is
/// `exports`). Edits use parser spans, so strings, comments and nested
/// identifiers are untouched; a regex would change programs.
fn entry_body(source: &str) -> Result<Entry, String> {
    let allocator = Allocator::default();
    let options = ParseOptions {
        allow_return_outside_function: true,
        ..ParseOptions::default()
    };
    let parsed = Parser::new(&allocator, source, SourceType::unambiguous())
        .with_options(options)
        .parse();
    if parsed.diagnostics.has_errors() {
        return Err(build_failed(&parsed));
    }
    let program = &parsed.program;
    let esm = program.source_type.is_module();
    let mut this = TopLevelThis(vec![]);
    this.visit_program(program);
    let commonjs = !esm && {
        let semantic = SemanticBuilder::new().build(program).semantic;
        let free = semantic.scoping().root_unresolved_references();
        !this.0.is_empty() || free.contains_key("module") || free.contains_key("exports")
    };
    let this_as = if esm { "void 0" } else { "exports" };
    // (start, end, replacement), disjoint.
    let mut edits: Vec<(u32, u32, &str)> =
        this.0.iter().map(|s| (s.start, s.end, this_as)).collect();
    for statement in &program.body {
        let span = statement.span();
        match statement {
            Statement::ExportDeclaration(export) => {
                edits.push((span.start, export.declaration.span().start, ""));
                // A declaration can omit its terminator from its span.
                edits.push((span.end, span.end, ";"));
            }
            Statement::ExportNamedDeclaration(_) => edits.push((span.start, span.end, ";")),
            Statement::ExportDefaultDeclaration(export) => {
                let declaration = export.declaration.span();
                let named = match &export.declaration {
                    ExportDefaultDeclarationKind::FunctionDeclaration(f) => f.id.is_some(),
                    ExportDefaultDeclarationKind::ClassDeclaration(c) => c.id.is_some(),
                    _ => false,
                };
                if named {
                    edits.push((span.start, declaration.start, ""));
                    edits.push((span.end, span.end, ";"));
                } else {
                    edits.push((span.start, declaration.start, "void ("));
                    edits.push((declaration.end, span.end, ");"));
                }
            }
            _ => {}
        }
    }
    edits.sort_by_key(|e| (e.0, e.1));
    let mut body = String::new();
    let mut last = 0;
    for (start, end, replacement) in edits {
        body.push_str(&source[last..start as usize]);
        body.push_str(replacement);
        last = end as usize;
    }
    body.push_str(&source[last..]);
    Ok(Entry { body, commonjs })
}

/// Spans of `this` that bind to the entry's top level: not inside a
/// non-arrow function or a class body, except a class element's computed
/// key, which is evaluated in the enclosing scope.
struct TopLevelThis(Vec<Span>);

impl<'a> Visit<'a> for TopLevelThis {
    fn visit_this_expression(&mut self, it: &ThisExpression) {
        self.0.push(it.span);
    }
    fn visit_function(&mut self, _: &Function<'a>, _: ScopeFlags) {}
    fn visit_class_body(&mut self, body: &ClassBody<'a>) {
        for element in &body.body {
            if let Some(key) = element.property_key().filter(|_| element.computed()) {
                self.visit_property_key(key);
            }
        }
    }
}

/// `buildAndStoreBundle`: build, write `entry.js` and `bundle.js` under the
/// version's directory (overwriting), and hash the bundle.
///
/// # Errors
/// A build error ([`build`]) or an I/O failure, as its message.
pub fn build_and_store(
    root: &Path,
    artifact_id: &str,
    version_id: &str,
    source: &str,
) -> Result<BundleResult, String> {
    validate_user_bundle(source)?;
    let out_dir = root.join(artifact_id).join(version_id);
    std::fs::create_dir_all(&out_dir).map_err(|e| e.to_string())?;
    std::fs::write(out_dir.join("entry.js"), source).map_err(|e| e.to_string())?;
    let bundle = build(source)?;
    let path = bundle_file_path(root, artifact_id, version_id);
    std::fs::write(&path, &bundle).map_err(|e| e.to_string())?;
    let sha256_hex = hex(&Sha256::digest(bundle.as_bytes()));
    tracing::info!(
        artifact_id,
        version_id,
        sha256 = sha256_hex,
        bytes = bundle.len(),
        "artifact.bundle.built"
    );
    Ok(BundleResult {
        sha256_hex,
        bytes: bundle.len(),
        path,
    })
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes.iter().fold(String::new(), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn imports_are_refused_by_the_first_pattern_that_finds_one() {
        assert_eq!(
            validate_user_bundle("const a = require('fs'); import x from 'y';").unwrap_err(),
            "bundler: import not allowed: y"
        );
        assert_eq!(
            validate_user_bundle("import('z')").unwrap_err(),
            "bundler: import not allowed: z"
        );
        assert!(validate_user_bundle("const important = 1; // import nothing").is_ok());
    }

    #[test]
    fn builds_a_minified_iife_that_keeps_behaviour() {
        let out = build(
            "function greet(name) { return 'hi ' + name; }\ndocument.title = greet('x'); // end",
        )
        .unwrap();
        assert!(out.ends_with('\n'), "{out}");
        assert!(!out.contains("greet"), "locals are mangled: {out}");
        assert!(out.contains("document.title"), "{out}");
        assert!(out.len() < 80, "{out}");
    }

    #[test]
    fn syntax_errors_fail_with_the_bundler_prefix() {
        let err = build("let = ;").unwrap_err();
        assert!(err.starts_with("bundler: build failed: "), "{err}");
    }

    #[test]
    fn stores_entry_and_bundle_and_hashes_the_bundle() {
        let dir = tempfile::tempdir().unwrap();
        let r = build_and_store(dir.path(), "a", "v", "window.x = 1 + 2;").unwrap();
        let bytes = std::fs::read(&r.path).unwrap();
        assert_eq!(r.bytes, bytes.len());
        assert_eq!(r.sha256_hex, hex(&Sha256::digest(&bytes)));
        assert_eq!(
            std::fs::read_to_string(dir.path().join("a/v/entry.js")).unwrap(),
            "window.x = 1 + 2;"
        );
        assert!(build_and_store(dir.path(), "a", "w", "require('fs')").is_err());
        assert!(!dir.path().join("a/w").exists(), "refused before writing");
    }
}
