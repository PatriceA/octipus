//! Feeds and pages fetched for an artifact, and scripts a model wrote.

use octipus_hostile::{check, text};
use std::time::{Duration, Instant};

use serde_json::json;

use crate::{pipeline, render, source, toolbox};

#[test]
fn feeds() {
    let sample = "<rss><channel><item><title><![CDATA[A]]></title><link>https://x</link></item></channel></rss>";
    let pieces = [
        "<item>",
        "</item>",
        "<entry>",
        "</entry>",
        "<title>",
        "</title>",
        "<link href=\"",
        "<![CDATA[",
        "]]>",
        "<",
    ];
    let many = "<entry></entry>".repeat(6_000);
    let start = Instant::now();
    assert_eq!(source::parse_rss(&many).len(), 6_000);
    let took = start.elapsed();
    assert!(took < Duration::from_secs(5), "6,000 entries took {took:?}");
    check(text(&pieces, &[sample]), |t| {
        let _ = source::parse_rss(&t);
    });
}

#[test]
fn pages() {
    let pieces = [
        "<script>",
        "</script>",
        "<script",
        "<!--",
        "-->",
        "<html>",
        "\u{85}",
        "</body>",
        "\"",
        "=",
        " onclick=\"",
        "'",
        "/",
        "{{",
        "}}",
        "{{#each a}}",
        "{{/each}}",
        "{{ a.b",
        "<x-widget id=\"a\"/>",
        "<x-widget ",
        "type='",
    ];
    let sample =
        "<body onload='a()'><script>run()</script>{{#each data.a}}{{this.b}}{{/each}}</body>";
    let data = json!({"a": [{"b": 1}, {"b": "x"}]});
    check(text(&pieces, &[sample]), |t| {
        let _ = render::extract_interactive_script(&t);
        assert!(!render::sanitize_template(&t).contains("<script>"));
        let _ = render::render_template(&t, &data, None);
        let _ = pipeline::resolve_widget_tags(&t, &[("a".into(), "b".into())]);
    });
}

#[test]
fn scraped_pages_and_markdown() {
    let pieces = [
        "<div>",
        "</div>",
        "<div",
        "<div class='a'>",
        "<div a",
        " b=c",
        ">",
        "<",
        "&#",
        "9",
        ";",
        "&#x",
        "&amp;",
        "[a",
        "](",
        ")",
        "**",
        "*",
        "`",
        "\r",
        "\t",
        "# ",
        "- ",
        "```\n",
        "\n",
    ];
    let sample =
        "<div class='a'><div>x</div><p>y &amp; z</p></div>\n# A\n[b](https://c) **d** *e* `f`\n";
    check(text(&pieces, &[sample]), |t| toolbox::hostile_input(&t));
}
