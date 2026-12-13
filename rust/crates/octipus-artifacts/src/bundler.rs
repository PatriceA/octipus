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
//! failed: `. Entry-point exports are discarded while their declarations
//! and side effects are retained, as for esbuild's IIFE output.

use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use oxc_allocator::Allocator;
use oxc_ast::ast::{ExportDefaultDeclarationKind, Statement};
use oxc_codegen::{Codegen, CodegenOptions};
use oxc_minifier::{Minifier, MinifierOptions};
use oxc_parser::Parser;
use oxc_span::{GetSpan, SourceType};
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
    let source = entry_body(source)?;
    // The newline keeps a trailing `//` comment from swallowing the closer.
    let wrapped = format!("(()=>{{\n{source}\n}})();");
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, &wrapped, SourceType::cjs()).parse();
    if parsed.diagnostics.has_errors() {
        let messages = parsed
            .diagnostics
            .errors()
            .map(|e| e.message.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        tracing::error!(messages, "artifact.bundle.failed");
        return Err(format!("bundler: build failed: {messages}"));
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

/// An IIFE has no exports. Use parser spans so strings, comments and nested
/// identifiers are untouched; removing exports with a regex changes programs.
fn entry_body(source: &str) -> Result<String, String> {
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, source, SourceType::unambiguous()).parse();
    if parsed.diagnostics.has_errors() {
        let messages = parsed
            .diagnostics
            .errors()
            .map(|e| e.message.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        tracing::error!(messages, "artifact.bundle.failed");
        return Err(format!("bundler: build failed: {messages}"));
    }
    let mut out = String::new();
    let mut last = 0;
    for statement in &parsed.program.body {
        let span = statement.span();
        let replacement = match statement {
            Statement::ExportDeclaration(export) => {
                Some(export.declaration.span().source_text(source).to_owned())
            }
            Statement::ExportNamedDeclaration(_) => Some(String::new()),
            Statement::ExportDefaultDeclaration(export) => {
                let declaration = export.declaration.span().source_text(source);
                let named = match &export.declaration {
                    ExportDefaultDeclarationKind::FunctionDeclaration(f) => f.id.is_some(),
                    ExportDefaultDeclarationKind::ClassDeclaration(c) => c.id.is_some(),
                    _ => false,
                };
                Some(if named {
                    declaration.to_owned()
                } else {
                    format!("void ({declaration});")
                })
            }
            _ => None,
        };
        if let Some(replacement) = replacement {
            out.push_str(&source[last..span.start as usize]);
            out.push_str(&replacement);
            // A declaration can omit its terminator from its span.
            out.push(';');
            last = span.end as usize;
        }
    }
    out.push_str(&source[last..]);
    Ok(out)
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
