//! Generated bad input for what the server reads from outside
//! (docs/plans/heavy-testing.md, step 5): gateway messages, mail, documents,
//! web pages, sound and shared skills.

use std::io::Write as _;

use octipus_hostile::{bytes, changed_json, check, json, text};
use serde_json::{Value, json};

use crate::routes::{
    calendar, documents_worker, email, mail, node_body, plugin_host, records, skill_exchange,
    skill_registry, spaces, tasks, voice,
};
use crate::{document_export, gateway, policy, schedule_fire};

const HTML: &[&str] = &[
    "<div>",
    "</div>",
    "<b>",
    "<table>",
    "<tr>",
    "<td>",
    "<p>",
    "<a href=\"",
    "\">",
    "<img src='x'",
    ">",
    "<",
    "</",
    "<style>",
    "</style>",
    "<script>",
    "<!--",
    "-->",
    "&amp;",
    "&#x1F600;",
    "&",
    "<svg>",
    "<math>",
    "<template>",
    "<select>",
    " style=\"a:url(",
    "javascript:",
    "<li>",
    "<br>",
    "=",
    "\"",
    "http://10.0.0.1/",
];
const PAGE: &str = "<html><head><title>A</title><meta name='author' content='b'></head><body><article><h1>A</h1>\
<p>Some words here, and more of them.</p><a href='https://x.example/'>x</a><img src='https://x.example/a.png'>\
</article></body></html>";

#[test]
fn gateway_messages() {
    let schema: Value =
        serde_json::from_str(include_str!("../../../../contract/ws-messages.schema.json")).unwrap();
    let kinds = schema["x-messages"]["clientToServer"].as_object().unwrap();
    let mut samples: Vec<Value> = kinds
        .iter()
        .map(|(kind, shape)| {
            let mut message = json!({"type": kind});
            for (name, field) in shape["properties"].as_object().into_iter().flatten() {
                message[name] = field
                    .get("const")
                    .cloned()
                    .unwrap_or_else(|| match field["type"].as_str() {
                        Some("array") => json!(["x"]),
                        Some("object") => json!({"a": "b"}),
                        Some("integer" | "number") => json!(1),
                        Some("boolean") => json!(true),
                        _ => json!("x"),
                    });
            }
            message
        })
        .collect();
    samples.push(json!({"type": "ping"}));
    check(changed_json(samples), |v| {
        let _ = gateway::protocol::parse_value(&v);
    });
    check(json(&["type", "chat.send", "message", "sessionId"]), |v| {
        let _ = gateway::protocol::parse_value(&v);
    });
    check(
        text(
            &["{", "[", "\"type\":", "\"", "}", "]", ","],
            &["{\"type\":\"ping\"}"],
        ),
        |t| {
            let _ = gateway::protocol::parse_client_message(&t);
            let _ = serde_json::from_str::<Value>(&t)
                .map_err(|e| schedule_fire::json_parse_error(&t, &e));
            for kind in [
                "application/json",
                "application/x-www-form-urlencoded",
                "text/plain",
            ] {
                let _ = node_body::parse(kind, t.as_bytes());
            }
        },
    );
}

#[test]
fn forms() {
    let sample =
        "--b\r\nContent-Disposition: form-data; name=\"a\"; filename=\"b\"\r\n\r\nx\r\n--b--\r\n";
    check(bytes(vec![sample.into()]), |b| {
        let _ = node_body::parse("multipart/form-data; boundary=b", &b);
    });
    let pieces = ["multipart/form-data", "; boundary=", "\"", "b", ";"];
    check(text(&pieces, &["multipart/form-data; boundary=b"]), |t| {
        let _ = node_body::parse(&t, sample.as_bytes());
    });
}

#[test]
fn mail_messages() {
    let sample = "From: \"A B\" <a@x.example>\r\nTo: b@x.example, c@x.example\r\nSubject: =?utf-8?q?h=C3=A9?=\r\n\
Date: Mon, 28 Dec 2026 10:00:00 +0100\r\nMessage-ID: <1@x>\r\nReferences: <0@x>\r\nMIME-Version: 1.0\r\n\
Content-Type: multipart/mixed; boundary=b\r\n\r\n--b\r\nContent-Type: text/html; charset=utf-8\r\n\r\n<p>x</p>\r\n\
--b\r\nContent-Type: message/rfc822\r\n\r\nSubject: in\r\n\r\ny\r\n--b\r\nContent-Type: text/calendar\r\n\
Content-Disposition: attachment; filename*=utf-8''a.ics\r\nContent-Transfer-Encoding: base64\r\n\r\nQUJD\r\n--b--\r\n";
    let read = |raw: &[u8]| {
        let _ = mail::parse::parse_raw_message(raw);
        let _ = mail::parse::attachments_of(raw);
        let _ = mail::parse::header_date(raw);
    };
    check(bytes(vec![sample.into()]), |b| read(&b));
    let pieces = [
        "Subject: ",
        "From: ",
        "\r\n",
        "\r\n\r\n",
        "--b",
        "Content-Type: multipart/mixed; boundary=b\r\n\r\n--b\r\n",
        "Content-Type: message/rfc822\r\n\r\n",
        "=?utf-8?b?",
        "?=",
        "<",
        ">",
        ",",
        "(",
        "\"",
        ";",
    ];
    check(text(&pieces, &[sample]), |t| read(t.as_bytes()));
    let pieces = [
        "\"",
        "<",
        ">",
        "@",
        ",",
        ";",
        "(",
        "=?utf-8?q?",
        "?=",
        "a@b.c",
        "dkim=pass",
        "header.d=",
    ];
    let samples = [
        "A <a@x.example>, \"B, C\" <b@x.example>",
        "mx.example; dkim=pass header.d=x.example; spf=fail",
    ];
    check(text(&pieces, &samples), |t| email::hostile_input(&t));
}

#[test]
fn html() {
    // Every table ends the one before; its text goes in front of it.
    let start = std::time::Instant::now();
    assert!(crate::html_tree::parse(&"<table>&".repeat(40_000)).is_some());
    let took = start.elapsed();
    assert!(took < std::time::Duration::from_secs(5), "tables: {took:?}");
    // Each of them is left out of what an agent reads.
    let start = std::time::Instant::now();
    plugin_host::hostile_page(&"<input>".repeat(40_000));
    let took = start.elapsed();
    assert!(took < std::time::Duration::from_secs(5), "inputs: {took:?}");
    check(text(HTML, &[PAGE]), |t| {
        let _ = email::sanitize_mail(&t);
        let _ = mail::parse::sanitize_email_html(&t);
        let _ = mail::parse::html_to_text(&t);
        let _ = calendar::html_to_text(&t);
        plugin_host::hostile_page(&t);
    });
}

fn office(parts: &[(&str, &str)]) -> Vec<u8> {
    let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let deflated = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated);
    for (name, body) in parts {
        zip.start_file(*name, deflated).unwrap();
        zip.write_all(body.as_bytes()).unwrap();
    }
    zip.finish().unwrap().into_inner()
}

fn workbook(sheet: &str) -> Vec<u8> {
    office(&[
        (
            "[Content_Types].xml",
            "<Types xmlns=\"http://schemas.openxmlformats.org/package/2006/content-types\"/>",
        ),
        (
            "_rels/.rels",
            "<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\"><Relationship Id=\"r1\" \
Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument\" Target=\"xl/workbook.xml\"/></Relationships>",
        ),
        (
            "xl/workbook.xml",
            "<workbook xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\" \
xmlns:r=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships\"><sheets>\
<sheet name=\"One\" sheetId=\"1\" r:id=\"r1\"/></sheets></workbook>",
        ),
        (
            "xl/_rels/workbook.xml.rels",
            "<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\"><Relationship Id=\"r1\" \
Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet\" Target=\"worksheets/sheet1.xml\"/></Relationships>",
        ),
        ("xl/worksheets/sheet1.xml", sheet),
    ])
}

fn sheet(cells: &[(&str, &str)]) -> String {
    let rows: Vec<String> = cells
        .iter()
        .map(|(at, value)| {
            let row = at.trim_start_matches(|c: char| c.is_ascii_uppercase());
            format!("<row r=\"{row}\"><c r=\"{at}\"><v>{value}</v></c></row>")
        })
        .collect();
    let rows = rows.concat();
    format!(
        "<worksheet xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\"><sheetData>{rows}</sheetData></worksheet>"
    )
}

#[test]
fn documents() {
    let document = "<w:document><w:p><w:pPr><w:pStyle w:val=\"Heading1\"/></w:pPr><w:t>One &amp; two</w:t></w:p></w:document>";
    let slide = "<p:sld><a:p><a:t>One</a:t></a:p></p:sld>";
    let samples = vec![
        office(&[("word/document.xml", document)]),
        office(&[
            ("ppt/slides/slide1.xml", slide),
            ("ppt/notesSlides/notesSlide1.xml", slide),
        ]),
        workbook(&sheet(&[("A1", "1"), ("C3", "2")])),
    ];
    for (n, good) in samples.iter().enumerate() {
        assert_eq!(
            documents_worker::office_texts(good)
                .iter()
                .filter(|t| t.is_ok())
                .count(),
            1,
            "{n}"
        );
    }
    check(bytes(samples), |b| {
        let _ = documents_worker::office_texts(&b);
    });
    let pieces = [
        "<w:p>",
        "</w:p>",
        "<w:t>",
        "</w:t>",
        "<w:numPr/>",
        "&#",
        "&#xD800;",
        ";",
        "<",
        ">",
        "<!--",
        "<![CDATA[",
    ];
    check(text(&pieces, &[document]), |t| {
        let _ = documents_worker::office_texts(&office(&[("word/document.xml", &t)]));
    });
    let pieces = [
        "<row>",
        "<c r=\"ZZ99\">",
        "<c r=\"A0\">",
        "<c t=\"s\">",
        "<v>",
        "9",
        "1e999",
        "</v>",
        "</c>",
        "</row>",
        "<f>",
    ];
    check(text(&pieces, &[&sheet(&[("A1", "1")])]), |t| {
        let _ = documents_worker::office_texts(&workbook(&t));
    });
}

/// The most memory this process has held at once, in megabytes.
fn peak_memory() -> u64 {
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    let line = status
        .lines()
        .find_map(|l| l.strip_prefix("VmHWM:"))
        .unwrap();
    line.trim().trim_end_matches(" kB").parse::<u64>().unwrap() / 1024
}

#[test]
fn a_small_spreadsheet_does_not_take_much_memory() {
    let before = peak_memory();
    // Two cells with 99 million between them.
    let far = documents_worker::office_texts(&workbook(&sheet(&[("A1", "1"), ("CQ1048576", "2")])));
    let far = far[2].as_ref().unwrap();
    assert!(
        far.contains("A1: 1") && far.ends_with("CQ1048576: 2"),
        "{far:.200}"
    );
    let blown_up = workbook(&format!(
        "{}{}",
        sheet(&[("A1", "1")]),
        " ".repeat(300 << 20)
    ));
    assert!(blown_up.len() < 1 << 20);
    let texts = documents_worker::office_texts(&blown_up);
    assert!(texts.iter().all(Result::is_err));
    let took = peak_memory() - before;
    assert!(took < 700, "{took} MB");
}

#[test]
fn sound() {
    let mut wav = b"RIFF\x2c\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0\x40\x1f\0\0\x80\x3e\0\0\x02\0\x10\0data\x08\0\0\0".to_vec();
    wav.extend([1; 8]);
    assert!(voice::media::parse_wav(&wav).is_ok());
    check(bytes(vec![wav]), |b| {
        let _ = voice::media::parse_wav(&b);
    });
}

#[test]
fn shared_skills_and_policies() {
    let skill =
        "---\nname: a\ndescription: \"b\"\ntags: [x, y]\n---\n# A\n\n## Principles\n- one\n";
    let pieces = [
        "---",
        "\n",
        "name: ",
        "description: ",
        "- ",
        "## Principles\n",
        "[",
        "]",
        "\"",
        "|",
        ">",
        ":",
    ];
    check(text(&pieces, &[skill]), |t| {
        let _ = skill_registry::parse_skill_md(&t);
        let _ = skill_exchange::hostile_input(&t);
    });
    let _ = skill_registry::parse_skill_md(&format!("---\n{}a\n---\n", "- ".repeat(50_000)));
    let bundle = json!({"format": "octipus-skill-bundle", "version": 1, "skills": [
        {"name": "a", "description": "b", "content": "c", "principles": ["d"]}]});
    check(
        changed_json(vec![bundle, json!([{"name": "a", "content": "b"}])]),
        |v| {
            let _ = skill_exchange::hostile_input(&v.to_string());
        },
    );
    let pieces = [
        "[settings]\n",
        "a.b = ",
        "[[",
        "]]",
        "\"",
        "'''",
        "1",
        "true",
        "{",
        "}",
        "=",
        "\n",
    ];
    check(text(&pieces, &["[settings]\n\"a.b\" = true\n"]), |t| {
        let _ = policy::parse(&t);
    });
}

#[test]
fn what_people_type() {
    let pieces = [
        "tomorrow",
        "every ",
        "monday",
        " at ",
        "9am",
        "25:00",
        "2026-02-30",
        "12/31",
        "#a",
        "!1",
        "p1",
        "in ",
        "99999999999",
        " days",
        "\"",
        "\\",
        "https://",
        "%",
        "%F0%9F",
        "+",
    ];
    let samples = [
        "Call tomorrow at 9am every monday !1 #home",
        "2026-12-28T10:00:00Z",
        "yes 1",
    ];
    check(text(&pieces, &samples), |t| {
        tasks::hostile_input(&t);
        let _ = spaces::parse_js_date(&t);
        let _ = records::hono_decode(&t);
        let _ = voice::reply::parse_phone_reply(&t);
    });
}

#[test]
fn exported_answers() {
    let sample =
        "# A\n\n| a | b |\n|---|---|\n| 1 | **2** |\n\n- [x](https://y)\n\n```rust\nlet a;\n```\n";
    let pieces = [
        "# ", "|", "|-", ":-", "- ", "1. ", "```", "~~~", "**", "__", "*", "_", "`", "[", "](",
        ")", "> ", "\n", "---",
    ];
    check(text(&pieces, &[sample]), |t| {
        document_export::hostile_input(&t);
    });
}
