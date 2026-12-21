//! `src/core/artifacts/csp.ts`: the Content-Security-Policy of a hosted
//! artifact page. Subdomain isolation does most of the work; the policy is
//! the second layer, with the SDK and each version's bundle pinned by SHA-256.

use std::sync::LazyLock;

use base64::Engine as _;
use regress::Regex;

use crate::{Error, Result};

/// `https://host[:port]` or `https://*.host`, nothing else: the value is
/// spliced into a header where `;` or a space would start a new directive.
#[allow(clippy::expect_used)] // fixed pattern, compiled by the tests
static EMBED_ORIGIN_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^https?:\/\/(?:\*\.)?[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?(?:\.[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?)*(?::\d{1,5})?$")
        .expect("embed origin pattern")
});

/// What the page may reach (`artifacts.network`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Network {
    #[default]
    Default,
    /// No fetch or socket (not even the gateway); images only from `data:`/`blob:`.
    None,
}

/// `CspInput`.
#[derive(Debug, Clone, Default)]
pub struct CspInput<'a> {
    /// SHA-256 hashes (raw hex) of trusted scripts.
    pub script_sha256s: &'a [String],
    /// Origin of the gateway WS (`wss://gateway.example.com`).
    pub gateway_wss: Option<&'a str>,
    /// Extra `frame-ancestors` entries beyond `'self'`.
    pub frame_ancestors: &'a [String],
    pub network: Network,
}

/// `isEmbedOrigin`.
#[must_use]
pub fn is_embed_origin(value: &str) -> bool {
    EMBED_ORIGIN_RE.find(value).is_some()
}

/// `embedOriginSources`: the stored allow-list minus entries that are not an
/// origin (rows written before the API validated them; logged).
#[must_use]
pub fn embed_origin_sources(origins: &[String]) -> Vec<String> {
    origins
        .iter()
        .filter(|o| {
            let ok = is_embed_origin(o);
            if !ok {
                tracing::warn!(origin = %o, "artifact.csp.invalid_embed_origin — dropped from frame-ancestors");
            }
            ok
        })
        .cloned()
        .collect()
}

fn hex_to_base64(hex: &str) -> Result<String> {
    if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(Error::InvalidScriptHash);
    }
    let bytes: Vec<u8> = (0..32)
        .map(|i| u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16))
        .collect::<std::result::Result<_, _>>()
        .map_err(|_| Error::InvalidScriptHash)?;
    Ok(base64::engine::general_purpose::STANDARD.encode(bytes))
}

/// `buildEmbedCsp`.
///
/// # Errors
/// [`Error::InvalidScriptHash`] when a hash is not 64 hex characters (Node throws).
pub fn build_embed_csp(input: &CspInput<'_>) -> Result<String> {
    let hashes = input
        .script_sha256s
        .iter()
        .map(|h| Ok(format!("'sha256-{}'", hex_to_base64(h)?)))
        .collect::<Result<Vec<_>>>()?
        .join(" ");
    let closed = input.network == Network::None;
    let mut connect = vec![if closed { "'none'" } else { "'self'" }.to_owned()];
    if let (Some(gw), false) = (input.gateway_wss.filter(|g| !g.is_empty()), closed) {
        connect.push(gw.to_owned());
    }
    let mut frame_ancestors = vec!["'self'".to_owned()];
    frame_ancestors.extend(embed_origin_sources(input.frame_ancestors));

    Ok([
        "default-src 'none'".to_owned(),
        format!("connect-src {}", connect.join(" ")),
        // JS `.trim()` of an ASCII string: only the trailing space when no hashes.
        format!("script-src 'self' {hashes}").trim_end().to_owned(),
        "style-src 'self' 'unsafe-inline'".to_owned(),
        if closed {
            "img-src data: blob:"
        } else {
            "img-src 'self' data: https:"
        }
        .to_owned(),
        "font-src 'self' data:".to_owned(),
        format!("frame-ancestors {}", frame_ancestors.join(" ")),
        "base-uri 'none'".to_owned(),
        "form-action 'none'".to_owned(),
    ]
    .join("; "))
}

/// `embedCspHeader`: the policy plus `sandbox allow-scripts`, so the embed
/// has an opaque origin wherever it is opened (header only; `<meta>` ignores it).
#[must_use]
pub fn embed_csp_header(csp: &str) -> String {
    format!("{csp}; sandbox allow-scripts")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closed_page_reaches_nothing() {
        let h = vec!["ab".repeat(32)];
        let frames = vec!["https://*.example.com".into(), "https://x; sandbox".into()];
        let csp = build_embed_csp(&CspInput {
            script_sha256s: &h,
            gateway_wss: Some("wss://gw"),
            frame_ancestors: &frames,
            network: Network::None,
        })
        .unwrap();
        assert!(csp.contains("connect-src 'none';"));
        assert!(csp.contains("frame-ancestors 'self' https://*.example.com;"));
        assert!(csp.contains("script-src 'self' 'sha256-q6ur"));
        assert!(
            build_embed_csp(&CspInput {
                script_sha256s: &["zz".into()],
                ..CspInput::default()
            })
            .is_err()
        );
    }
}
