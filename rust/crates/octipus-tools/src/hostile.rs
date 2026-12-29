//! Web pages, repositories, model code and command output.

use octipus_hostile::{bytes, check, text};

use crate::repos::{java, manifests, symbol_reader, symbols};
use crate::{cli_agent, codemode, credential_redaction, filesystem, git, websearch};

#[test]
fn code() {
    use symbols::Lang::{Go, Java, JavaScript, Jsx, Python, Rust, Tsx, TypeScript};

    let pieces = [
        "(",
        ")",
        "{",
        "}",
        "[",
        "]",
        "=>",
        "function f(",
        "class A ",
        "class A {",
        "namespace A {",
        "interface A {",
        "mod a {",
        "impl A {",
        "type A struct {",
        "import ",
        "export ",
        "`${",
        "`",
        "'",
        "\"",
        "/*",
        "*/",
        "//",
        "def f():\n",
        "fn a() ",
        "a.b",
        "?",
        ":",
        "<T",
        ">",
        "await ",
        "return ",
        ";",
    ];
    check(
        text(
            &pieces,
            &["export async function run(a) { return `x${a}`; }"],
        ),
        |t| {
            let _ = codemode::source::parse(&t);
        },
    );
    let less = "f(a < 1); if (a < 2) { b = c < 3; }\n".repeat(2_000);
    let open = format!("export {}", "R&a<".repeat(5_000));
    // As the server reads them: the test program is the helper here.
    let helper = ["hostile::reads_code", "--exact", "--ignored", "--nocapture"];
    let reader = symbol_reader::Reader::of(std::env::current_exe().unwrap(), &helper);
    let reader = std::cell::RefCell::new(reader);
    let read = |t: &str, lang| reader.borrow_mut().symbols(t, lang).unwrap();
    let slow = "*+return ".repeat(11_000);
    let start = std::time::Instant::now();
    assert!(read(&slow, Rust).is_none());
    assert!(start.elapsed() < std::time::Duration::from_secs(5));
    assert_eq!(read("fn a() {}", Rust).unwrap()[0]["name"], "a");
    for lang in [TypeScript, Tsx, JavaScript, Jsx, Python, Rust, Go, Java] {
        assert!(symbols::extract_symbols(&open, lang).is_none());
        assert!(symbols::extract_symbols(&less, lang).is_some());
        check(text(&pieces, &["class A { b() { return 1 } }"]), |t| {
            let _ = read(&t, lang);
        });
    }
}

#[test]
#[ignore = "started by the test above"]
fn reads_code() {
    symbol_reader::serve();
}

#[test]
fn project_files() {
    let pieces = [
        "{",
        "}",
        "[",
        "]",
        "\"",
        "=",
        ":",
        "\n  ",
        "<project>",
        "<dependency>",
        "</dependency>",
        "<!--",
        "&amp;",
        "dependencies",
        "implementation(",
        "'a:b:1'",
        "require (",
        "[package]\n",
        "name",
        "${a}",
        "- ",
        "&a",
        "*a",
    ];
    let samples = [
        "{\"name\": \"a\", \"dependencies\": {\"b\": \"1\"}}",
        "[package]\nname = \"a\"\n[dependencies]\nb = { version = \"1\" }\n",
        "module a\nrequire (\n b v1.0.0\n)\n",
        "name: a\ndependencies:\n  b: ^1.0.0\n",
        "<project><artifactId>a</artifactId><dependencies><dependency><artifactId>b</artifactId></dependency></dependencies></project>",
        "dependencies {\n  implementation 'a:b:1'\n}\n",
    ];
    let deep = "- ".repeat(50_000) + "a";
    assert!(manifests::parse_manifest("pubspec.yaml", &deep, None).is_none());
    check(text(&pieces, &samples), |t| {
        for name in [
            "package.json",
            "Cargo.toml",
            "go.mod",
            "pyproject.toml",
            "pubspec.yaml",
            "pom.xml",
        ] {
            let _ = manifests::parse_manifest(name, &t, None);
        }
        let _ = java::parse_maven_pom(&t);
        let _ = cli_agent::toml_js::parse(&t);
        let _ = git::parse_status(&t);
    });
}

#[test]
fn pages_and_files() {
    let pieces = [
        "SwaggerUIBundle",
        "<redoc ",
        "url: \"",
        "spec-url=\"",
        ".json\"",
        "\"",
        "%",
        "%E0%A4",
        "%zz",
        "://",
        "@",
        "password=",
        "Bearer ",
    ];
    check(
        text(
            &pieces,
            &[
                "SwaggerUIBundle({url: \"/a.json\"})",
                "https://a:b@c/?token=d",
            ],
        ),
        |t| {
            let _ = websearch::api_document_url(&t, "https://x.example/");
            let _ = websearch::bot_wall(&t);
            let _ = websearch::is_openapi(&t);
            let _ = credential_redaction::decode_uri_component(&t);
        },
    );
    check(
        bytes(vec![
            "h\u{e9}llo".as_bytes().to_vec(),
            vec![0xff, 0xfe, 0x61, 0],
        ]),
        |b| {
            for encoding in ["utf8", "utf16le", "latin1", "base64", "hex", "x"] {
                let _ = filesystem::decode(&b, encoding);
            }
        },
    );
}
