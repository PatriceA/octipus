//! Request-side SAML regressions. Response verification lives in `auth_fixtures`.
#![allow(clippy::unwrap_used)]
use base64::{Engine as _, engine::general_purpose::STANDARD};
use octipus_security::saml::{Idp, OrgSamlConfig, Sp};
use serde_json::Value;
use std::io::Read as _;

fn fixture() -> Value {
    serde_json::from_str(include_str!("../../../../contract/fixtures/saml.json")).unwrap()
}

fn idp(url: Option<&str>) -> Idp {
    Idp::from_config(&OrgSamlConfig {
        saml_sso_url: url.map(str::to_owned),
        ..OrgSamlConfig::default()
    })
    .unwrap()
}

fn decode(url: &str) -> String {
    let (_, encoded) = url.rsplit_once("SAMLRequest=").unwrap();
    let b64 = encoded
        .replace("%2B", "+")
        .replace("%2F", "/")
        .replace("%3D", "=");
    let bytes = STANDARD.decode(b64).unwrap();
    let mut xml = String::new();
    flate2::read::DeflateDecoder::new(bytes.as_slice())
        .read_to_string(&mut xml)
        .unwrap();
    xml
}

#[test]
fn caller_id_and_time_change_only_the_two_contract_attributes() {
    let f = fixture();
    let cases = f["spRequests"]["cases"].as_object().unwrap();
    for (name, case) in cases {
        if case["login"]["ok"] != true {
            continue;
        }
        let sp = Sp::for_org(
            f["inputs"]["publicUrl"].as_str(),
            case["host"].as_str(),
            f["inputs"]["orgSlug"].as_str().unwrap(),
        );
        let provider = idp(case["ssoUrl"].as_str());
        for (id, time) in [
            (
                "_00000000-0000-4000-8000-000000000000",
                "2030-01-01T00:00:00.001Z",
            ),
            ("", ""),
            ("_&\"'<>{}é", "&\"'<>{}"),
        ] {
            let escape = |s: &str| {
                s.replace('&', "&amp;")
                    .replace('"', "&quot;")
                    .replace('\'', "&apos;")
                    .replace('<', "&lt;")
                    .replace('>', "&gt;")
                    .replace('{', "&#123;")
                    .replace('}', "&#125;")
            };
            let expected = case["login"]["authnRequest"]
                .as_str()
                .unwrap()
                .replace(
                    "ID=\"_contract-request-1\"",
                    &format!("ID=\"{}\"", escape(id)),
                )
                .replace(
                    "IssueInstant=\"2026-06-01T00:00:00.000Z\"",
                    &format!("IssueInstant=\"{}\"", escape(time)),
                );
            let url = sp.login_request_redirect_url(&provider, id, time).unwrap();
            assert_eq!(decode(&url), expected, "{name}");
            assert_eq!(
                url,
                sp.login_request_redirect_url(&provider, id, time).unwrap()
            );
        }
    }
}

#[test]
fn query_and_fragment_boundaries_preserve_samlifys_separator() {
    let sp = Sp::for_org(None, None, "org");
    for (base, separator) in [
        ("https://idp.example/sso", '?'),
        ("https://idp.example/sso?", '?'),
        ("https://idp.example/sso?tenant=1", '&'),
        ("https://idp.example/sso?tenant=1&", '&'),
        ("https://idp.example/sso#fragment?tenant=1", '?'),
        ("https://idp.example/sso?#fragment", '?'),
        ("https://idp.example/sso?tenant=1#fragment", '&'),
    ] {
        let url = sp
            .login_request_redirect_url(&idp(Some(base)), "_id", "time")
            .unwrap();
        assert!(
            url.starts_with(&format!("{base}{separator}SAMLRequest=")),
            "{base}"
        );
        assert!(decode(&url).contains("ID=\"_id\""));
        assert!(!url.contains("RelayState="));
        assert!(!url.contains("Signature="));
        assert!(!url.contains("SigAlg="));
    }
}

#[test]
fn missing_and_empty_sso_endpoints_return_exact_error_without_mutation() {
    let sp = Sp::for_org(None, None, "org");
    for url in [None, Some("")] {
        let provider = idp(url);
        let before = provider.clone();
        assert_eq!(
            sp.login_request_redirect_url(&provider, "_id", "time")
                .unwrap_err()
                .0,
            "ERR_NO_REDIRECT_SSO_ENDPOINT"
        );
        assert_eq!(provider, before);
    }
}

#[test]
fn public_url_wins_and_metadata_endpoint_matches_request_endpoint() {
    let sp = Sp::for_org(
        Some("https://public.example/prefix"),
        Some("ignored.example"),
        "org",
    );
    let url = sp
        .login_request_redirect_url(&idp(Some("https://idp.example/sso")), "_id", "time")
        .unwrap();
    let xml = decode(&url);
    let metadata = sp.metadata_xml();
    assert!(metadata.contains("entityID=\"https://public.example/prefix/api/saml/org/metadata\""));
    assert!(metadata.contains("Location=\"https://public.example/prefix/api/saml/org/acs\""));
    assert!(xml.contains(
        "AssertionConsumerServiceURL=\"https://public.example/prefix/api/saml/org/acs\""
    ));
    assert!(xml.contains(
        "<saml:Issuer>https://public.example/prefix/api/saml/org/metadata</saml:Issuer>"
    ));
    assert!(!metadata.contains("ignored.example"));
    assert!(!xml.contains("ignored.example"));
}

#[test]
fn request_generation_benchmark_reports_time_without_a_flaky_threshold() {
    let sp = Sp::for_org(None, Some("contract.example"), "org");
    let provider = idp(Some("https://idp.example/sso"));
    let start = std::time::Instant::now();
    for _ in 0..100 {
        let metadata = sp.metadata_xml();
        assert!(metadata.contains("WantAssertionsSigned=\"true\""));
        let url = sp
            .login_request_redirect_url(&provider, "_id", "time")
            .unwrap();
        assert!(decode(&url).contains("ID=\"_id\""));
    }
    eprintln!(
        "SAML SP: 100 metadata + redirect + decode cycles {:?} (observational)",
        start.elapsed()
    );
}
