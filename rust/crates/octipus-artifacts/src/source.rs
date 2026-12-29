//! The pure halves of src/core/artifacts/refresh.ts: the RSS/Atom item
//! extractor and the dotted `jsonpath` of an `http` source. The fetching
//! itself is the API's (it owns the SSRF guard and the database).

use std::collections::{HashMap, VecDeque};
use std::sync::{LazyLock, Mutex, PoisonError};

use serde_json::{Value, json};

/// `regex`, which never backtracks: a feed is anybody's, and one of unclosed
/// tags kept the JavaScript patterns busy for minutes.
fn re(pattern: &str) -> regex::Regex {
    regex::Regex::new(pattern).unwrap_or_else(|e| unreachable!("static pattern: {e}"))
}

fn element(tag: &str) -> String {
    format!(r"<(?-u:{tag}\b)[^>]*>(.*?)</(?-u:{tag})>")
}

static OPEN_RE: LazyLock<regex::Regex> =
    LazyLock::new(|| re(r"(?i)<(?:(?-u:item\b)|(?-u:(entry)\b))[^>]*>"));
static CLOSE_RE: LazyLock<regex::Regex> =
    LazyLock::new(|| re(r"(?i)</(?:(?-u:item)|(?-u:(entry)))>"));
static LINK_HREF_RE: LazyLock<regex::Regex> =
    LazyLock::new(|| re(r#"(?i)<(?-u:link)[^>]*href="([^"]+)""#));
static CDATA_RE: LazyLock<regex::Regex> = LazyLock::new(|| re(r"(?s)<!\[CDATA\[(.*?)\]\]>"));

/// What each `<item …>` or `<entry …>` holds up to the next `</item>` or
/// `</entry>`. In one pass: any number of tags may stay open.
fn items(xml: &str) -> Vec<&str> {
    let mut ends = [VecDeque::new(), VecDeque::new()];
    for tag in CLOSE_RE.captures_iter(xml) {
        ends[usize::from(tag.get(1).is_some())].push_back(tag.get_match().range());
    }
    let mut out = Vec::new();
    let mut done = 0;
    for tag in OPEN_RE.captures_iter(xml) {
        let open = tag.get_match();
        if open.start() < done {
            continue;
        }
        let ends = &mut ends[usize::from(tag.get(1).is_some())];
        while ends.pop_front_if(|end| end.start < open.end()).is_some() {}
        if let Some(end) = ends.pop_front() {
            out.push(&xml[open.end()..end.start]);
            done = end.end;
        }
    }
    out
}

/// `parseRss`: `{ title, link, pubDate, summary }` per `<item>`/`<entry>`.
#[must_use]
pub fn parse_rss(xml: &str) -> Vec<Value> {
    items(xml)
        .into_iter()
        .map(|block| {
            let field = |tag: &str| strip_cdata(pick(block, tag));
            let title = field("title").unwrap_or_default();
            let link = field("link")
                .or_else(|| LINK_HREF_RE.captures(block).map(|c| c[1].to_owned()))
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
    // Tags are fixed identifiers, never input. Built once: a feed can have
    // thousands of entries.
    static BUILT: LazyLock<Mutex<HashMap<String, regex::Regex>>> = LazyLock::new(Mutex::default);
    let pattern = {
        let mut built = BUILT.lock().unwrap_or_else(PoisonError::into_inner);
        let pattern = built.entry(tag.to_owned());
        pattern
            .or_insert_with(|| re(&format!("(?is){}", element(tag))))
            .clone()
    };
    pattern.captures(block).map(|c| c[1].to_owned())
}

/// `stripCdata`: every `<![CDATA[…]]>` replaced by its content.
fn strip_cdata(s: Option<String>) -> Option<String> {
    let s = s?;
    Some(CDATA_RE.replace_all(&s, "$1").into_owned())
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
    fn items_left_open_take_no_time() {
        let xml = format!("{}<item>a</item>", "<item><entry>b</entry>".repeat(50_000));
        let found = items(&xml);
        // The first <item> goes to the only </item>.
        assert_eq!(found.len(), 1);
        assert!(found[0].ends_with("<item>a"));
        let xml = "<item><entry>b</entry>".repeat(50_000);
        assert_eq!(items(&xml), vec!["b"; 50_000]);
    }

    #[test]
    fn json_paths() {
        let v = json!({ "a": { "b": [ { "c": 1 } ] } });
        assert_eq!(apply_json_path(&v, "a.b.0.c"), Some(&json!(1)));
        assert_eq!(apply_json_path(&v, "a.x.c"), None);
        assert_eq!(apply_json_path(&v, "a.b..c"), Some(&json!(1)));
    }
}
