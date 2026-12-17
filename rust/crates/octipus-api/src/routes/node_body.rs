//! Node's request body (`parseBody`, src/api/http/app.ts) as the JSON the
//! native handlers read.
//!
//! Node hands every route `ctx.body` parsed by content type: multipart as an
//! object of its fields, an empty body as `undefined`, urlencoded as an object
//! of strings (`Object.fromEntries(new URLSearchParams(text))`: the last of a
//! repeated key wins), JSON (a `json` content type, or text that starts with
//! `{` or `[`) as `JSON.parse` or, unparsable, the text itself, and anything
//! else as the text. The route schema then checks that value.
//!
//! [`canonical`] turns the buffered bytes into the JSON of that value, so a
//! handler that reads JSON sees what a Node route sees: a urlencoded form is
//! an object, a plain text body a string (which an object schema refuses with
//! Node's 422), `undefined` no bytes at all.

use axum::body::Bytes;
use axum::http::{HeaderMap, HeaderValue, Method, header};
use serde_json::{Map, Value};

/// The JSON of Node's `ctx.body` for these bytes, and the content type the
/// handler should see. `None`: the body stays as it is (`GET`/`HEAD`, whose
/// body Node never reads).
pub(crate) fn canonical(method: &Method, headers: &mut HeaderMap, bytes: Bytes) -> Bytes {
    if matches!(*method, Method::GET | Method::HEAD) {
        return bytes;
    }
    let kind = headers
        .get(header::CONTENT_TYPE)
        .map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned())
        .unwrap_or_default();
    let value = parse(&kind, &bytes);
    let out = match value {
        None => Bytes::new(),
        Some(v) => Bytes::from(v.to_string()),
    };
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    headers.insert(header::CONTENT_LENGTH, HeaderValue::from(out.len()));
    out
}

/// `parseBody` without the method check: `None` is `undefined`.
pub(crate) fn parse(kind: &str, bytes: &[u8]) -> Option<Value> {
    if kind.contains("multipart/form-data") {
        return multipart(kind, bytes).map(Value::Object);
    }
    // `Response.text()`: UTF-8 with replacement, a leading BOM dropped.
    let text = String::from_utf8_lossy(bytes);
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    if text.is_empty() {
        return None;
    }
    if kind.contains("application/x-www-form-urlencoded") {
        let mut out = Map::new();
        for (k, v) in url::form_urlencoded::parse(text.as_bytes()) {
            // `Object.fromEntries`: the first position, the last value.
            out.insert(k.into_owned(), Value::String(v.into_owned()));
        }
        return Some(Value::Object(out));
    }
    if kind.contains("json") || text.starts_with('{') || text.starts_with('[') {
        return Some(serde_json::from_str::<Value>(text).map_or_else(
            |_| Value::String(text.to_owned()),
            octipus_models::js::normalize,
        ));
    }
    Some(Value::String(text.to_owned()))
}

/// `request.formData()` as `parseBody` folds it: a repeated name becomes an
/// array. `None` (a malformed body) is the `catch` that answers `undefined`.
// ponytail: a file part is `{}` (what `JSON.stringify` makes of a Blob), so a
// JSON route refuses or ignores it as Node's schema would; no JSON route reads
// files. Part headers other than Content-Disposition are ignored.
fn multipart(kind: &str, bytes: &[u8]) -> Option<Map<String, Value>> {
    let boundary = kind.split(';').find_map(|p| {
        let p = p.trim();
        let v = p
            .strip_prefix("boundary=")
            .or_else(|| p.strip_prefix("BOUNDARY="))?;
        Some(v.trim_matches('"').to_owned())
    })?;
    if boundary.is_empty() {
        return None;
    }
    let delimiter = format!("--{boundary}");
    let text = bytes;
    let mut out = Map::new();
    let mut rest = after(text, delimiter.as_bytes())?;
    loop {
        if rest.starts_with(b"--") {
            return Some(out);
        }
        rest = rest.strip_prefix(b"\r\n")?;
        let head_end = find(rest, b"\r\n\r\n")?;
        let head = String::from_utf8_lossy(&rest[..head_end]).into_owned();
        rest = &rest[head_end + 4..];
        let next = find(rest, format!("\r\n{delimiter}").as_bytes())?;
        let content = &rest[..next];
        rest = &rest[next + 2 + delimiter.len()..];
        let disposition = head
            .lines()
            .find(|l| l.to_ascii_lowercase().starts_with("content-disposition:"))?;
        let name = param(disposition, "name")?;
        let value = if param(disposition, "filename").is_some() {
            Value::Object(Map::new())
        } else {
            Value::String(String::from_utf8_lossy(content).into_owned())
        };
        match out.get_mut(&name) {
            Some(Value::Array(list)) => list.push(value),
            Some(prev) => {
                let first = prev.take();
                *prev = Value::Array(vec![first, value]);
            }
            None => {
                out.insert(name, value);
            }
        }
    }
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

fn after<'a>(hay: &'a [u8], needle: &[u8]) -> Option<&'a [u8]> {
    find(hay, needle).map(|i| &hay[i + needle.len()..])
}

/// `name="…"` of a Content-Disposition header.
fn param(header: &str, key: &str) -> Option<String> {
    header.split(';').skip(1).find_map(|p| {
        let (k, v) = p.trim().split_once('=')?;
        (k.trim().eq_ignore_ascii_case(key)).then(|| v.trim().trim_matches('"').to_owned())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_like_node_parse_body() {
        assert_eq!(parse("application/json", b""), None);
        assert_eq!(parse("text/plain", b"\xef\xbb\xbf"), None);
        assert_eq!(
            parse("application/json", br#"{"a":1}"#),
            Some(json!({"a": 1}))
        );
        assert_eq!(parse("text/plain", br#"{"a":1}"#), Some(json!({"a": 1})));
        assert_eq!(parse("", b"[1]"), Some(json!([1])));
        assert_eq!(parse("application/json", b"{oops"), Some(json!("{oops")));
        assert_eq!(parse("text/plain", b"hello"), Some(json!("hello")));
        assert_eq!(parse("application/json", b"7"), Some(json!(7)));
        assert_eq!(parse("", b"7"), Some(json!("7")));
        assert_eq!(
            parse(
                "application/x-www-form-urlencoded; charset=utf-8",
                b"a=1&b=x+y&a=%C3%A9"
            ),
            Some(json!({"a": "é", "b": "x y"}))
        );
        // `includes`, case-sensitive like Node.
        assert_eq!(
            parse("Application/X-WWW-Form-Urlencoded", b"a=1"),
            Some(json!("a=1"))
        );
    }

    #[test]
    fn multipart_fields_and_files() {
        let body = b"--XX\r\nContent-Disposition: form-data; name=\"a\"\r\n\r\none\r\n--XX\r\nContent-Disposition: form-data; name=\"a\"\r\n\r\ntwo\r\n--XX\r\nContent-Disposition: form-data; name=\"f\"; filename=\"x.txt\"\r\nContent-Type: text/plain\r\n\r\nbytes\r\n--XX--\r\n";
        assert_eq!(
            parse("multipart/form-data; boundary=XX", body),
            Some(json!({"a": ["one", "two"], "f": {}}))
        );
        assert_eq!(parse("multipart/form-data; boundary=XX", b"junk"), None);
        assert_eq!(parse("multipart/form-data", body), None);
    }

    #[test]
    fn canonical_rewrites_type_and_length() {
        let mut h = HeaderMap::new();
        h.insert(
            header::CONTENT_TYPE,
            "application/x-www-form-urlencoded".parse().unwrap(),
        );
        let out = canonical(&Method::POST, &mut h, Bytes::from_static(b"name=a"));
        assert_eq!(&out[..], br#"{"name":"a"}"#);
        assert_eq!(h[header::CONTENT_TYPE], "application/json");
        assert_eq!(h[header::CONTENT_LENGTH], "12");
        let mut h = HeaderMap::new();
        assert!(canonical(&Method::DELETE, &mut h, Bytes::new()).is_empty());
        let mut h = HeaderMap::new();
        assert_eq!(
            &canonical(&Method::GET, &mut h, Bytes::from_static(b"x"))[..],
            b"x"
        );
    }
}
