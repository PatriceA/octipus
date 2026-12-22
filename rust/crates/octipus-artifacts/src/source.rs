//! The pure halves of src/core/artifacts/refresh.ts: the RSS/Atom item
//! extractor and the dotted `jsonpath` of an `http` source. The fetching
//! itself is the API's (it owns the SSRF guard and the database).

use std::sync::LazyLock;

use serde_json::{Value, json};

use crate::js_regex;

static ITEM_RE: LazyLock<regress::Regex> =
    LazyLock::new(|| js_regex(r"<(item|entry)\b[^>]*>([\s\S]*?)<\/\1>", true));
static LINK_HREF_RE: LazyLock<regress::Regex> =
    LazyLock::new(|| js_regex(r#"<link[^>]*href="([^"]+)""#, true));
static CDATA_RE: LazyLock<regress::Regex> =
    LazyLock::new(|| js_regex(r"<!\[CDATA\[([\s\S]*?)\]\]>", false));

/// `parseRss`: `{ title, link, pubDate, summary }` per `<item>`/`<entry>`.
#[must_use]
pub fn parse_rss(xml: &str) -> Vec<Value> {
    ITEM_RE
        .find_iter(xml)
        .filter_map(|m| m.group(2).map(|g| &xml[g]))
        .map(|block| {
            let field = |tag: &str| strip_cdata(pick(block, tag));
            let title = field("title").unwrap_or_default();
            let link = field("link")
                .or_else(|| {
                    LINK_HREF_RE
                        .find(block)
                        .and_then(|m| m.group(1).map(|g| block[g].to_owned()))
                })
                .unwrap_or_default();
            let pub_date = field("pubDate").or_else(|| field("updated"));
            let summary = field("description")
                .or_else(|| field("summary"))
                .unwrap_or_default();
            json!({
                "title": octipus_models::js::trim(&title),
                "link": octipus_models::js::trim(&link),
                "pubDate": pub_date,
                "summary": octipus_models::js::trim(&summary),
            })
        })
        .collect()
}

/// `pick`: the inner text of the first `<tag …>…</tag>` (case-insensitive).
fn pick(block: &str, tag: &str) -> Option<String> {
    // Tags are fixed identifiers, never input.
    let re = js_regex(&format!(r"<{tag}\b[^>]*>([\s\S]*?)<\/{tag}>"), true);
    re.find(block)
        .and_then(|m| m.group(1).map(|g| block[g].to_owned()))
}

/// `stripCdata`: every `<![CDATA[…]]>` replaced by its content.
fn strip_cdata(s: Option<String>) -> Option<String> {
    let s = s?;
    let mut out = String::with_capacity(s.len());
    let mut last = 0;
    for m in CDATA_RE.find_iter(&s) {
        out.push_str(&s[last..m.start()]);
        if let Some(g) = m.group(1) {
            out.push_str(&s[g]);
        }
        last = m.end();
    }
    out.push_str(&s[last..]);
    Some(out)
}

/// `applyJsonPath`: `a.b.0.c` on parsed data; `None` where JavaScript reads
/// `undefined`. Unlike the data bus path, parts are not trimmed or skipped.
#[must_use]
pub fn apply_json_path<'a>(data: &'a Value, path: &str) -> Option<&'a Value> {
    path.split('.').try_fold(data, |cur, part| match cur {
        // `cur[Number(part)]`: ponytail: decimal indices only ("1e0" misses).
        Value::Array(a) => {
            let t = octipus_models::js::trim(part);
            let i = if t.is_empty() {
                Some(0)
            } else {
                t.parse::<usize>().ok()
            };
            i.and_then(|i| a.get(i))
        }
        Value::Object(o) => o.get(part),
        _ => None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rss_and_atom_items() {
        let xml = r#"<rss><channel><title>Feed</title>
<item><title><![CDATA[ One & <b>two</b> ]]></title><link>https://e.x/1</link><pubDate>Mon</pubDate><description>d</description></item>
<ITEM><title>Two</title></ITEM>
</channel></rss>
<feed><entry><title>A</title><link rel="alternate" href="https://e.x/a"/><updated>2026</updated><summary> s </summary></entry></feed>"#;
        assert_eq!(
            Value::Array(parse_rss(xml)),
            json!([
                { "title": "One & <b>two</b>", "link": "https://e.x/1", "pubDate": "Mon", "summary": "d" },
                { "title": "Two", "link": "", "pubDate": null, "summary": "" },
                { "title": "A", "link": "https://e.x/a", "pubDate": "2026", "summary": "s" },
            ])
        );
    }

    #[test]
    fn json_paths() {
        let v = json!({ "a": { "b": [ { "c": 1 } ] } });
        assert_eq!(apply_json_path(&v, "a.b.0.c"), Some(&json!(1)));
        assert_eq!(apply_json_path(&v, "a.x.c"), None);
        assert_eq!(apply_json_path(&v, "a.b..c"), Some(&json!(1)));
    }
}
