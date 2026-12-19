//! Artifacts library parity: the same ops over two identically seeded
//! databases (and bundle directories), one run by Node's src/core/artifacts
//! (tests/artifacts-peer.ts), one by this crate. Every op result and the
//! tables afterwards must be equal once generated ids and times are
//! normalised: rendered pages, extracted scripts, CSPs, slug suggestions and
//! conflicts, written and restored versions (rows, current pointer, bundle
//! carried forward), share-link verification and viewer-token authorization.
//! `fixtures/artifacts.json` is Node's answer, recorded with
//! `RECORD_ARTIFACTS_FIXTURE=1`; it keeps the check alive once src/ is gone.
//! Needs Docker and, for the live comparison, the repository's `node_modules`.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "../../octipus-db/tests/common/mod.rs"]
mod common;

#[path = "cases/edge_cases.rs"]
mod edge_cases;

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use common::{Pg, node_command, repo_root};
use octipus_artifacts::csp::{
    CspInput, Network, build_embed_csp, embed_csp_header, is_embed_origin,
};
use octipus_artifacts::render::{
    RssItem, builtin_template, escape_html, escape_template_value, extract_interactive_script,
    render_rss_feed, render_template, sanitize_template,
};
use octipus_artifacts::repository::get_version;
use octipus_artifacts::share_link::{mint_share_link, verify_share_link_token};
use octipus_artifacts::slug::{
    is_valid_slug, public_slug_conflict, slug_from_title, slug_taken_conflict, suggest_free_slug,
};
use octipus_artifacts::version_writer::{WriteVersion, restore_version, write_version};
use octipus_artifacts::viewer_access::{ViewerRevocations, authorize_artifact_viewer_token};
use octipus_security::artifact_token::{ArtifactClaims, ArtifactTokenKey, sign};
use serde_json::{Map, Value, json};
use sqlx::PgPool;

const JWT_SECRET: &str = "test-only-jwt-secret-0123456789abcdef";
const U1: &str = "11111111-1111-4111-8111-111111111111";
const U2: &str = "22222222-2222-4222-8222-222222222222";
const W1: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
const W2: &str = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
const A1: &str = "a1000000-0000-4000-8000-000000000001";
const A2: &str = "a2000000-0000-4000-8000-000000000002";
const A3: &str = "a3000000-0000-4000-8000-000000000003";
const A4: &str = "a4000000-0000-4000-8000-000000000004";
const A5: &str = "a5000000-0000-4000-8000-000000000005";
const A6: &str = "a6000000-0000-4000-8000-000000000006";
const V1: &str = "f1000000-0000-4000-8000-000000000001";
const V2: &str = "f2000000-0000-4000-8000-000000000002";
const L1: &str = "e1000000-0000-4000-8000-000000000001";
const L2: &str = "e2000000-0000-4000-8000-000000000002";
const L3: &str = "e3000000-0000-4000-8000-000000000003";
/// Ids the seed fixes; every other uuid is generated.
const SEEDED: [&str; 15] = [U1, U2, W1, W2, A1, A2, A3, A4, A5, A6, V1, V2, L1, L2, L3];
/// 2100-01-01: tokens that outlive the test.
const FAR: i64 = 4_102_444_800;

fn fixture() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/artifacts.json")
}

/// Users, two workspaces, six artifacts (one deleted, two public in W2),
/// two versions of A1 (V1 current with bound handlers and a seeded bundle,
/// V2 an agent refresh's) and three share links of A1 (live, revoked,
/// expired) whose tokens are `tok-live`, `tok-revoked`, `tok-expired`.
async fn seeded() -> (Pg, PgPool, tempfile::TempDir) {
    let pg = Pg::start();
    let pool = PgPool::connect(&pg.url).await.unwrap();
    let migrations =
        octipus_db::read_migrations(&repo_root().join(octipus_db::MIGRATIONS_DIR)).unwrap();
    octipus_db::migrate(&mut pool.acquire().await.unwrap(), &migrations)
        .await
        .unwrap();
    let setup = format!(
        "INSERT INTO users (id, username, email) VALUES ('{U1}', 'u1', 'u1@example.test'), ('{U2}', 'u2', 'u2@example.test');
         INSERT INTO workspaces (id, user_id, kind, name, slug, files_dir) VALUES
           ('{W1}', '{U1}', 'personal', 'P', 'p', '/w/p'), ('{W2}', NULL, 'shared', 'S', 's', '/w/s');
         INSERT INTO artifacts (id, slug, workspace_id, created_by_user_id, title, type, visibility, created_at, updated_at, deleted_at) VALUES
           ('{A1}', 'report', '{W1}', '{U1}', 'Report', 'html', 'workspace', '2026-01-01Z', '2026-01-01Z', NULL),
           ('{A2}', 'report-2', '{W1}', '{U1}', 'Report 2', 'html', 'public', '2026-01-02Z', '2026-01-02Z', NULL),
           ('{A3}', 'report-5', '{W1}', '{U1}', 'R5', 'html', 'private', '2026-01-03Z', '2026-01-03Z', NULL),
           ('{A4}', 'report-3', '{W2}', '{U2}', 'R3', 'html', 'public', '2026-01-04Z', '2026-01-04Z', NULL),
           ('{A5}', 'news', '{W2}', '{U2}', 'News', 'news', 'public', '2026-01-05Z', '2026-01-05Z', NULL),
           ('{A6}', 'gone', '{W1}', '{U1}', 'Gone', 'html', 'public', '2026-01-06Z', '2026-01-06Z', '2026-02-01Z');
         INSERT INTO artifact_versions (id, artifact_id, html_template, css, schema_json, js_bundle_sha256, change_summary, created_by_user_id, created_at) VALUES
           ('{V1}', '{A1}', '<button data-octi-h=\"h0\">Go</button>', 'b{{color:red}}', '{{}}', NULL, 'first', '{U1}', '2026-01-01Z'),
           ('{V2}', '{A1}', '<p>{{{{data.x}}}}</p>', '', '{{\"origin\":\"agent-refresh\"}}', '{sha}', 'refresh', NULL, '2026-01-02Z');
         UPDATE artifacts SET current_version_id = '{V1}' WHERE id = '{A1}';
         INSERT INTO artifact_share_links (id, artifact_id, token_hash, scope_json, expires_at, created_by_user_id, revoked_at, created_at) VALUES
           ('{L1}', '{A1}', encode(sha256('tok-live'), 'hex'), '{{\"rows\":[1,2]}}', '2100-01-01Z', '{U1}', NULL, '2026-01-01Z'),
           ('{L2}', '{A1}', encode(sha256('tok-revoked'), 'hex'), '{{}}', '2100-01-01Z', '{U1}', '2026-01-02Z', '2026-01-02Z'),
           ('{L3}', '{A1}', encode(sha256('tok-expired'), 'hex'), '{{}}', '2026-01-03Z', '{U1}', NULL, '2026-01-03Z');",
        sha = "ab".repeat(32),
    );
    sqlx::raw_sql(sqlx::AssertSqlSafe(setup))
        .execute(&pool)
        .await
        .unwrap();
    let bundles = tempfile::tempdir().unwrap();
    let seed = bundles.path().join(A1).join(V1);
    std::fs::create_dir_all(&seed).unwrap();
    std::fs::write(seed.join("bundle.js"), "SEED").unwrap();
    (pg, pool, bundles)
}

fn token(aid: &str, wid: &str, iat: i64, exp: i64, slid: Option<&str>) -> String {
    let key = ArtifactTokenKey::resolve(None, Some(JWT_SECRET)).unwrap();
    sign(
        &ArtifactClaims {
            aid: aid.into(),
            wid: wid.into(),
            iat,
            exp,
            slid: slid.map(Into::into),
        },
        &key,
    )
    .unwrap()
}

/// The ops, in the peer's format.
#[allow(clippy::too_many_lines)]
fn ops() -> Vec<Value> {
    let mut ops = Vec::new();
    let mut push = |v: Value| ops.push(v);
    let data = json!({
        "feed": {"items": [
            {"title": "A & B", "link": "https://x.test/?a=1&b=2", "pubDate": "Mon", "summary": "<b>hi</b>"},
            {"title": "C", "link": "/c", "pubDate": null},
        ]},
        "rows": [1, 2.5, -0.0, 1e21, 1.5e-7, true, null, [1, [2, null]], {"k": "v"}, "x y"],
        "default": "{{data.secret}}",
        "secret": "S",
        "d": "Status online=yes",
        "code": "<button onclick=go()>Go</button> done",
        "nested": {"a": [{"b": "deep"}, {"b": "second"}]},
        "ws": "a\u{a0}b\u{2028}c\u{feff}d\u{85}e\tf",
    });
    for t in ["dashboard", "news", "table"] {
        push(json!({"fn": "render", "builtin": t, "data": data, "title": "T <1> & \"2\""}));
    }
    for t in [
        "<p>{{data.d}}</p>",
        "<pre>{{data.code}}</pre>",
        "<a href={{data.d}} title='{{ data.code }}'>x</a>",
        "{{data.nested.a.1.b}}|{{data.nested.a.01.b}}|{{data.nested.a.1e0.b}}|{{data.nested.a.-0.b}}|{{data.nested.a.1.5.b}}|{{data.nested.a.length}}",
        "{{#each data.nested.a}}<i>{{this.b}}/{{data.d}}/{{this}}</i>{{/each}}",
        "{{#each data.rows}}[{{this}}]{{/each}}",
        "{{#each data.missing}}x{{/each}}|{{#each data.d}}x{{/each}}",
        "{{ }}|{{data}}|{{title}}|{{data.ws}}|{{data.default}}",
        "<scr{{data.d}}ipt>alert(1)</script>",
        "<img src=x {{data.d}}>",
        "<div onclick=\"x()\" ONMouseOver='y()'/onload=z>t</div><svg/onload=q()>",
        "<script>bad()</script ><p>keep</p><script>tail",
        "<scr<script>ipt>alert(1)</script></script>x",
        "<p>\u{17f}cript {{data.d}}</p><ſcript>k</ſcript>",
    ] {
        push(json!({"fn": "render", "template": t, "data": data}));
    }
    push(json!({"fn": "render", "template": "{{title}}", "data": {}}));
    // `String(value)` throws on an own `toString` key; `valueOf` alone does not.
    for (t, d) in [
        ("<p>{{data.o}}</p>", json!({"o": {"toString": "x"}})),
        (
            "{{#each data.l}}{{this}}{{/each}}",
            json!({"l": [1, [{"toString": null}]]}),
        ),
        (
            "{{data.o}}|{{data.o.toString}}",
            json!({"o": {"valueOf": 1, "toString": 2}}),
        ),
        ("{{data.o}}", json!({"o": {"valueOf": {"toString": 1}}})),
    ] {
        push(json!({"fn": "render", "template": t, "data": d}));
    }
    for h in [
        "<img src=\"x\"onerror=alert(1)>",
        "<a/onclick=go() href=y>",
        "<p onclick = \"a\" onfocus='b'>",
        "x <script src=a></script> y",
        "<b on=1 onx=2 on-y=3>",
    ] {
        push(json!({"fn": "sanitize", "html": h}));
    }
    for h in [
        "<p>no js</p>",
        "<button onclick=\"go(&quot;x&quot;, &#39;y&#039; &amp;&amp; &lt;z&gt;)\">Go</button><script>function go(){}</script>",
        "<script type=\"module\">a()</script><script type='application/json'>{\"a\":1}</script><script TYPE=text/template>t</script>",
        "<script src=\"https://cdn/x.js\"></script><p onclick=f()>x</p>",
        "<script src=x></script>",
        "<script type=\"text/<b>evil</b>\">x</script>",
        "<div ONCLICK='a()' onKeyDown=b()></div><script>unterminated",
        "<img/onerror=boom()><script></script>",
        "<script type=\" text/javascript \">x</script>",
    ] {
        push(json!({"fn": "extract", "html": h}));
    }
    for v in [
        json!(null),
        json!("a&b<c>d\"e'f`g=h/i{j}k l\tm\u{a0}n\u{feff}o\u{85}p"),
        json!(1.0),
        json!(0.1),
        json!(123_456_789_012_345_680_000.0),
        json!(false),
        json!([1, "a", null, [2, [3]], {"x": 1}]),
        json!({}),
        json!({"toString": "x"}),
        json!([{"toString": 1}]),
        json!({"valueOf": 1}),
    ] {
        push(json!({"fn": "escape", "value": v}));
    }
    let h = "0123456789abcdef".repeat(4);
    for input in [
        json!({"scriptSha256s": []}),
        json!({"scriptSha256s": [h, h.to_uppercase()], "gatewayWss": "wss://gw.example.com", "frameAncestors": ["https://a.example", "https://*.b.example:8443", "http://localhost:3000", "https://x; sandbox allow-same-origin", "https://-bad.example", "HTTPS://UPPER.example", "https://a..b"]}),
        json!({"scriptSha256s": [h], "gatewayWss": "wss://gw", "network": "none"}),
        json!({"scriptSha256s": [h], "gatewayWss": "", "network": "default"}),
        json!({"scriptSha256s": ["abc"]}),
        json!({"scriptSha256s": [format!("{}zz", &h[..62])]}),
    ] {
        push(json!({"fn": "csp", "input": input}));
    }
    for o in [
        "https://a.b",
        "http://a:1",
        "https://a:123456",
        "https://*.a",
        "https://a/",
        "ftp://a",
        "https://a.b\n",
        "https://a.b ",
    ] {
        push(json!({"fn": "origin", "value": o}));
    }
    for t in [
        "Hello, World!",
        "  Café Über—Report 2026! ",
        "ＦＵＬＬ　ｗｉｄｔｈ ①②",
        "ﬁnance ǅ İstanbul ẞ",
        "日本語",
        "---a---b---",
        &format!("{}-tail", "x".repeat(63)),
        "ΣΊΣΥΦΟΣ",
    ] {
        push(json!({"fn": "slugFromTitle", "title": t}));
    }
    for s in [
        "a",
        "a-b",
        "-a",
        "a-",
        "A",
        "a_b",
        &"a".repeat(64),
        &"a".repeat(65),
        "",
        "a--b",
    ] {
        push(json!({"fn": "slugValid", "slug": s}));
    }
    push(
        json!({"fn": "rss", "input": {"title": "T&<>", "link": "https://x/?a&b", "items": [
            {"title": "a<", "link": "l&", "pubDate": "d>", "summary": "s&"},
            {"title": "b", "link": "m", "pubDate": null},
            {"title": "c", "link": "n", "pubDate": ""},
        ]}}),
    );
    push(json!({"fn": "rss", "input": {"title": "empty", "link": "e", "items": []}}));

    // Slugs: W1 holds report, report-2, report-5 (gone is deleted); W2 has report-3 public.
    for (ws, slug, public) in [
        (W1, "report", false),
        (W1, "report-2", false),
        (W1, "report", true),
        (W1, "gone", false),
        (W1, "fresh", false),
        (W1, &"r".repeat(64), false),
        (W1, "-", false),
        (W1, "Ünï", false),
        (W2, "report", true),
    ] {
        push(json!({"fn": "suggest", "ws": ws, "slug": slug, "public": public}));
    }
    push(json!({"fn": "taken", "ws": W1, "slug": "report", "public": false}));
    push(json!({"fn": "taken", "ws": W1, "slug": "report", "public": true}));
    push(json!({"fn": "publicConflict", "ws": W1, "slug": "report-3"}));
    push(json!({"fn": "publicConflict", "ws": W2, "slug": "report-3"}));
    push(json!({"fn": "publicConflict", "ws": W1, "slug": "news"}));
    push(json!({"fn": "publicConflict", "ws": W1, "slug": "gone"}));

    // Versions.
    let write = |template: &str, prev: Option<&str>, provided: bool, script: Option<&str>| {
        json!({"fn": "write", "input": {
            "artifactId": A1, "template": template, "css": ".c{}", "changeSummary": "edit",
            "userId": U1, "previousVersionId": prev, "templateProvided": provided, "script": script,
        }})
    };
    push(write("<p>css only</p>", Some(V1), false, None));
    push(write(
        "<button data-octi-h=\"h0\">Go</button>",
        Some(V1),
        true,
        None,
    ));
    push(write("<p>plain</p>", Some(V1), true, None));
    push(write(
        "<button onclick=\"go()\">Go</button><script>function go(){}</script>",
        Some(V1),
        true,
        None,
    ));
    push(write(
        "<p>x</p><script>   </script>",
        Some(V1),
        true,
        Some("  \n "),
    ));
    push(write("<p>x</p>", None, true, Some("answer()")));
    push(write(
        "<script src=x></script><script type=text/plain>t</script>",
        Some(V1),
        false,
        None,
    ));
    push(write("<p>{{secret:api}}</p>", Some(V1), true, None));
    push(write("<p>ok</p>", Some(""), false, None));
    push(json!({"fn": "restore", "artifactId": A1, "targetVersionId": V1, "userId": U1}));
    push(json!({"fn": "restore", "artifactId": A1, "targetVersionId": V2, "userId": U2}));

    // Share links.
    for t in ["tok-live", "tok-revoked", "tok-expired", "tok-unknown", ""] {
        push(json!({"fn": "verifyLink", "token": t}));
    }
    push(
        json!({"fn": "mintVerify", "artifactId": A2, "userId": U1, "ttl": 5, "scope": {"a": [1, {"b": null}]}}),
    );
    push(
        json!({"fn": "mintVerify", "artifactId": A2, "userId": U1, "ttl": 99_999_999, "scope": null}),
    );
    push(json!({"fn": "mintVerify", "artifactId": A2, "userId": U2, "ttl": 3600}));
    // Fractional TTLs are JS numbers: milliseconds kept, clamp applied first.
    for ttl in [90.6, 59.4, -5.5, 2_592_000.75] {
        push(json!({"fn": "mintVerify", "artifactId": A2, "userId": U1, "ttl": ttl}));
    }
    push(
        json!({"fn": "write", "input": {"artifactId": A2, "template": "${vault.key}", "css": "", "changeSummary": "", "userId": U1, "templateProvided": true}}),
    );

    // Viewer tokens.
    let past = 1_700_000_000;
    for (tok, aid) in [
        (token(A1, W1, past, FAR, None), A1),
        (token(A1, W2, past, FAR, None), A1),
        (token(A1, W1, past, FAR, Some(L1)), A1),
        (token(A1, W1, past, FAR, Some(L2)), A1),
        (token(A1, W1, past, FAR, Some(L3)), A1),
        (token(A2, W1, past, FAR, Some(L1)), A2),
        (token(A6, W1, past, FAR, None), A6),
        (token(A1, W1, past, 1_000, None), A1),
        (token(A1, W1, past, FAR, None), A2),
        ("not.a.token".into(), A1),
    ] {
        push(json!({"fn": "authorize", "token": tok, "artifactId": aid}));
    }
    push(json!({"fn": "revoke", "artifactId": A1}));
    push(json!({"fn": "authorize", "token": token(A1, W1, past, FAR, None), "artifactId": A1}));
    push(json!({"fn": "authorize", "token": token(A1, W1, FAR - 10, FAR, None), "artifactId": A1}));
    push(json!({"fn": "authorize", "token": token(A2, W1, past, FAR, None), "artifactId": A2}));
    ops
}

fn s<'a>(op: &'a Value, k: &str) -> &'a str {
    op[k].as_str().unwrap_or("")
}

fn error(e: &octipus_artifacts::Error) -> Value {
    json!({"error": e.to_string()})
}

fn carried(root: &Path, aid: &str, vid: &str) -> bool {
    std::fs::read_to_string(root.join(aid).join(vid).join("bundle.js")).is_ok_and(|b| b == "SEED")
}

#[allow(clippy::too_many_lines)]
async fn rust(
    db: &PgPool,
    root: &Path,
    rev: &ViewerRevocations,
    key: &ArtifactTokenKey,
    op: &Value,
) -> Value {
    let now_ms = || {
        i64::try_from(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis(),
        )
        .unwrap()
    };
    match s(op, "fn") {
        "render" => {
            let t = op["builtin"]
                .as_str()
                .map_or(s(op, "template"), |b| builtin_template(b).unwrap());
            match render_template(t, &op["data"], op["title"].as_str()) {
                Ok(html) => Value::from(html),
                Err(e) => error(&e),
            }
        }
        "sanitize" => Value::from(sanitize_template(s(op, "html"))),
        "extract" => {
            let x = extract_interactive_script(s(op, "html"));
            json!({"template": x.template, "source": x.source, "warnings": x.warnings})
        }
        "escape" => match (
            escape_html(Some(&op["value"])),
            escape_template_value(Some(&op["value"])),
        ) {
            (Ok(a), Ok(b)) => json!([a, b]),
            (Err(e), _) | (_, Err(e)) => error(&e),
        },
        "csp" => {
            let i = &op["input"];
            let strings = |k: &str| -> Vec<String> {
                i[k].as_array()
                    .map(|a| a.iter().map(|x| x.as_str().unwrap().to_owned()).collect())
                    .unwrap_or_default()
            };
            let (hashes, frames) = (strings("scriptSha256s"), strings("frameAncestors"));
            let input = CspInput {
                script_sha256s: &hashes,
                gateway_wss: i["gatewayWss"].as_str(),
                frame_ancestors: &frames,
                network: if i["network"] == "none" {
                    Network::None
                } else {
                    Network::Default
                },
            };
            match build_embed_csp(&input) {
                Ok(csp) => json!({"csp": csp, "header": embed_csp_header(&csp)}),
                Err(e) => error(&e),
            }
        }
        "origin" => Value::from(is_embed_origin(s(op, "value"))),
        "slugFromTitle" => Value::from(slug_from_title(s(op, "title"))),
        "slugValid" => Value::from(is_valid_slug(s(op, "slug"))),
        "rss" => {
            let i = &op["input"];
            let items: Vec<RssItem> = serde_json::from_value(i["items"].clone()).unwrap();
            Value::from(render_rss_feed(s(i, "title"), s(i, "link"), &items))
        }
        "suggest" => json!(
            suggest_free_slug(db, s(op, "ws"), s(op, "slug"), op["public"] == true)
                .await
                .unwrap()
        ),
        "taken" => json!(
            slug_taken_conflict(db, s(op, "ws"), s(op, "slug"), op["public"] == true)
                .await
                .unwrap()
        ),
        "publicConflict" => json!(
            public_slug_conflict(db, s(op, "ws"), s(op, "slug"))
                .await
                .unwrap()
        ),
        "write" => {
            let i = &op["input"];
            let w = WriteVersion {
                artifact_id: s(i, "artifactId"),
                template: s(i, "template"),
                css: s(i, "css"),
                change_summary: s(i, "changeSummary"),
                user_id: s(i, "userId"),
                previous_version_id: i["previousVersionId"].as_str(),
                template_provided: i["templateProvided"] == true,
                script: i["script"].as_str(),
            };
            match write_version(db, root, &w).await {
                Ok(r) => json!({
                    "versionId": r.version_id,
                    "warnings": r.warnings,
                    "buildSource": r.build_source,
                    "bundleCopied": carried(root, w.artifact_id, &r.version_id),
                }),
                Err(e) => error(&e),
            }
        }
        "restore" => {
            let target = get_version(db, s(op, "targetVersionId"))
                .await
                .unwrap()
                .unwrap();
            let aid = s(op, "artifactId");
            let id = restore_version(db, root, aid, &target, s(op, "userId"))
                .await
                .unwrap();
            json!({"versionId": id, "bundleCopied": carried(root, aid, &id)})
        }
        "verifyLink" => json!(verify_share_link_token(db, s(op, "token")).await.unwrap()),
        "mintVerify" => {
            let before = now_ms();
            let scope = op.get("scope").filter(|v| !v.is_null());
            let ttl = op["ttl"].as_f64().unwrap();
            let m = mint_share_link(db, s(op, "artifactId"), s(op, "userId"), ttl, scope)
                .await
                .unwrap();
            let expires: i64 = sqlx::query_scalar(
                "SELECT floor(extract(epoch FROM $1::timestamptz) * 1000)::bigint",
            )
            .bind(&m.expires_at)
            .fetch_one(db)
            .await
            .unwrap();
            #[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
            let ttl_seconds = ((expires - before) as f64 / 1000.0).round() as i64;
            json!({
                "id": m.id,
                "tokenShape": m.token.len() == 64 && m.token.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
                "ttlSeconds": ttl_seconds,
                "verified": verify_share_link_token(db, &m.token).await.unwrap(),
            })
        }
        "revoke" => {
            rev.revoke(s(op, "artifactId"), now_ms() / 1000);
            Value::Null
        }
        "authorize" => {
            let r = authorize_artifact_viewer_token(
                db,
                rev,
                key,
                s(op, "token"),
                s(op, "artifactId"),
                now_ms(),
            )
            .await
            .unwrap();
            r.map_or(
                Value::Null,
                |(payload, a)| json!({"payload": payload, "artifactId": a.id}),
            )
        }
        other => panic!("unknown op {other}"),
    }
}

/// The tables after the ops (same statements as the peer).
async fn state(db: &PgPool) -> Value {
    let rows = |sql: &'static str| async move {
        let text: String = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT COALESCE(json_agg(t), '[]')::text FROM ({sql}) t"
        )))
        .fetch_one(db)
        .await
        .unwrap();
        serde_json::from_str::<Value>(&text).unwrap()
    };
    json!({
        "artifacts": rows("SELECT id::text AS id, slug, current_version_id::text AS \"currentVersionId\", updated_at > created_at AS touched, \
            deleted_at IS NOT NULL AS deleted FROM artifacts ORDER BY id").await,
        "versions": rows("SELECT id::text AS id, artifact_id::text AS \"artifactId\", html_template AS \"htmlTemplate\", js_bundle_sha256 AS \"jsBundleSha256\", \
            css, schema_json AS \"schemaJson\", change_summary AS \"changeSummary\", created_by_user_id::text AS \"createdByUserId\" \
            FROM artifact_versions ORDER BY created_at, id").await,
        "links": rows("SELECT artifact_id::text AS \"artifactId\", scope_json AS \"scopeJson\", created_by_user_id::text AS \"createdByUserId\", \
            revoked_at IS NOT NULL AS revoked FROM artifact_share_links ORDER BY created_at, id").await,
    })
}

fn node(pg: &Pg, root: &Path, ops: &[Value]) -> Value {
    let out = node_command(
        &pg.url,
        &repo_root().join("rust/crates/octipus-artifacts/tests/artifacts-peer.ts"),
    )
    .env("ARTIFACT_BUNDLES_DIR", root)
    .arg(Value::Array(ops.to_vec()).to_string())
    .output()
    .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "artifacts peer failed:\n{stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_str(stdout.lines().last().unwrap()).unwrap()
}

/// Keys sorted, numbers as f64, generated uuids numbered in order of first
/// appearance (seeded ones kept), ISO times as `<time>`.
fn normalise(v: &Value) -> Value {
    fn canon(v: &Value) -> Value {
        match v {
            Value::Object(o) => {
                let mut keys: Vec<_> = o.keys().collect();
                keys.sort();
                Value::Object(
                    keys.into_iter()
                        .map(|k| (k.clone(), canon(&o[k])))
                        .collect::<Map<_, _>>(),
                )
            }
            Value::Array(a) => Value::Array(a.iter().map(canon).collect()),
            Value::Number(n) => json!(n.as_f64().unwrap()),
            other => other.clone(),
        }
    }
    fn walk(
        v: &mut Value,
        ids: &mut HashMap<String, String>,
        uuid: &regress::Regex,
        time: &regress::Regex,
    ) {
        match v {
            Value::String(s) => {
                if time.find(s).is_some() {
                    *s = "<time>".into();
                    return;
                }
                let mut out = String::new();
                let mut last = 0;
                for m in uuid.find_iter(s) {
                    let r = m.range();
                    let id = &s[r.clone()];
                    out.push_str(&s[last..r.start]);
                    if SEEDED.contains(&id) {
                        out.push_str(id);
                    } else {
                        let n = ids.len();
                        out.push_str(
                            ids.entry(id.to_owned())
                                .or_insert_with(|| format!("<id-{n}>")),
                        );
                    }
                    last = r.end;
                }
                out.push_str(&s[last..]);
                *s = out;
            }
            Value::Array(a) => a.iter_mut().for_each(|x| walk(x, ids, uuid, time)),
            Value::Object(o) => o.values_mut().for_each(|x| walk(x, ids, uuid, time)),
            _ => {}
        }
    }
    let uuid = regress::Regex::new("[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}")
        .unwrap();
    let time = regress::Regex::new(r"^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}\.\d{3}Z$").unwrap();
    let mut v = canon(v);
    walk(&mut v, &mut HashMap::new(), &uuid, &time);
    v
}

fn first_diff(a: &Value, b: &Value, path: &str) -> Option<String> {
    match (a, b) {
        (Value::Array(x), Value::Array(y)) if x.len() == y.len() => x
            .iter()
            .zip(y)
            .enumerate()
            .find_map(|(i, (p, q))| first_diff(p, q, &format!("{path}/{i}"))),
        (Value::Object(x), Value::Object(y)) if x.len() == y.len() => {
            x.iter().find_map(|(k, p)| {
                y.get(k).map_or(Some(format!("{path}/{k} missing")), |q| {
                    first_diff(p, q, &format!("{path}/{k}"))
                })
            })
        }
        _ if a == b => None,
        _ => Some(format!("{path}: rust {a} vs node {b}")),
    }
}

async fn rust_answer(ops: &[Value]) -> Value {
    let (_pg, db, bundles) = seeded().await;
    let rev = ViewerRevocations::default();
    let key = ArtifactTokenKey::resolve(None, Some(JWT_SECRET)).unwrap();
    let mut out = Vec::new();
    for op in ops {
        out.push(rust(&db, bundles.path(), &rev, &key, op).await);
    }
    normalise(&json!({"out": out, "state": state(&db).await}))
}

fn recorded() -> Value {
    let text = std::fs::read_to_string(fixture())
        .expect("fixtures/artifacts.json (record with RECORD_ARTIFACTS_FIXTURE=1)");
    serde_json::from_str(&text).unwrap()
}

fn assert_same(got: &Value, want: &Value, what: &str) {
    let (g, w) = (&got["out"], &want["out"]);
    for i in 0..g.as_array().unwrap().len().max(w.as_array().unwrap().len()) {
        assert!(
            g[i] == w[i],
            "op {i} differs from {what} at {:?}",
            first_diff(&g[i], &w[i], "")
        );
    }
    assert!(
        got["state"] == want["state"],
        "tables differ from {what} at {:?}",
        first_diff(&got["state"], &want["state"], "")
    );
}

/// Node and Rust on twin databases: equal results and tables; Node's answer
/// is still the recorded fixture.
#[tokio::test]
async fn rust_artifacts_like_node() {
    let ops = ops();
    let from_node = {
        let (pg, _db, bundles) = seeded().await;
        normalise(&node(&pg, bundles.path(), &ops))
    };
    let got = rust_answer(&ops).await;
    assert_same(&got, &from_node, "Node");
    if std::env::var_os("RECORD_ARTIFACTS_FIXTURE").is_some() {
        let mut text = serde_json::to_string_pretty(&from_node).unwrap();
        text.push('\n');
        std::fs::write(fixture(), text).unwrap();
    }
    assert_eq!(
        from_node,
        recorded(),
        "Node's answer moved away from the recorded fixture"
    );
}

/// Rust alone against the recorded Node answer (survives the removal of src/).
#[tokio::test]
async fn rust_artifacts_like_the_recorded_fixture() {
    assert_same(
        &rust_answer(&ops()).await,
        &recorded(),
        "the recorded fixture",
    );
}

/// The fixture exercises what it claims: bundles carried and not, builds
/// handed back, refusals, live and refused links and tokens.
#[test]
fn fixture_is_not_degenerate() {
    let want = recorded();
    let out = want["out"].as_array().unwrap();
    let writes: Vec<&Value> = out
        .iter()
        .filter(|o| o.get("bundleCopied").is_some())
        .collect();
    assert!(
        writes.iter().any(|w| w["bundleCopied"] == true)
            && writes.iter().any(|w| w["bundleCopied"] == false)
    );
    assert!(writes.iter().any(|w| w["buildSource"].is_string()));
    assert!(out.iter().any(|o| {
        o.get("error")
            .is_some_and(|e| e.as_str().unwrap().starts_with("Vault interpolation"))
    }));
    let auth: Vec<&Value> = out.iter().filter(|o| o.get("payload").is_some()).collect();
    assert!(auth.len() >= 3, "some tokens authorize");
    assert!(
        out.iter().filter(|o| o.is_null()).count() >= 8,
        "many are refused"
    );
}
