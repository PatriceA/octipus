//! SAML 2.0 SP login-response checks, compatible with
//! `src/api/routes/saml.ts`, which runs samlify 2.15.1 (`parseLoginResponse`,
//! POST binding) over xml-crypto 6.4.
//!
//! The SP and `IdP` are built per org from `org_sso_config` exactly as the Node
//! route builds them: SP entity id `{base}/api/saml/{slug}/metadata`, one
//! POST ACS `{base}/api/saml/{slug}/acs`, no response encryption, no replay
//! cache, no expected `InResponseTo`, clock drift `[0, 0]`, audience check on.
//! The `IdP` is trusted only through the certificate stored in the config.
//!
//! [`parse_login_response`] performs samlify's checks in its order and
//! returns its error codes; the route answers 401 to every one of them:
//! message type, status, signature (the first `Signature` of the response or
//! of a top-level assertion, xml-crypto Exclusive C14N + RSA), signature
//! wrapping, issuer, audience, destination/recipient, bearer confirmation,
//! `InResponseTo` consistency, session expiry and the `Conditions` window.
//! Values are then read from the signed assertion only.

use ring::signature::{self, UnparsedPublicKey};
use serde_json::{Map, Value};
use sha1::Sha1;
use sha2::{Digest, Sha256, Sha512};

use crate::crypto::node_base64_decode;
use crate::passkey::der_take;
use crate::xml::{C14n, Doc, NodeId};

const PROTOCOL_NS: &str = "urn:oasis:names:tc:SAML:2.0:protocol";
const DSIG_NS: &str = "http://www.w3.org/2000/09/xmldsig#";
const STATUS_SUCCESS: &str = "urn:oasis:names:tc:SAML:2.0:status:Success";
const BEARER: &str = "urn:oasis:names:tc:SAML:2.0:cm:bearer";
const ENVELOPED: &str = "http://www.w3.org/2000/09/xmldsig#enveloped-signature";
const EXC_C14N: &str = "http://www.w3.org/2001/10/xml-exc-c14n#";
const EXC_C14N_COMMENTS: &str = "http://www.w3.org/2001/10/xml-exc-c14n#WithComments";

/// A refusal, carrying samlify's / xml-crypto's error code or message.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct SamlError(pub String);

type SResult<T> = std::result::Result<T, SamlError>;

fn fail<T>(code: impl Into<String>) -> SResult<T> {
    Err(SamlError(code.into()))
}

/// One row of `org_sso_config`, the SAML part.
#[derive(Debug, Clone, Default)]
pub struct OrgSamlConfig {
    pub saml_enabled: bool,
    pub saml_entity_id: Option<String>,
    pub saml_sso_url: Option<String>,
    pub saml_x509_cert: Option<String>,
    pub saml_attribute_map: Map<String, Value>,
}

/// The service provider of one org.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sp {
    pub entity_id: String,
    pub acs_url: String,
}

impl Sp {
    /// `buildSp`: base URL is `oauth.publicUrl`, else `https://{Host}`, else
    /// `http://localhost:3005`.
    #[must_use]
    pub fn for_org(public_url: Option<&str>, host: Option<&str>, org_slug: &str) -> Self {
        let base = public_url.map_or_else(
            || {
                host.map_or_else(
                    || "http://localhost:3005".to_owned(),
                    |h| format!("https://{h}"),
                )
            },
            str::to_owned,
        );
        Self {
            entity_id: format!("{base}/api/saml/{org_slug}/metadata"),
            acs_url: format!("{base}/api/saml/{org_slug}/acs"),
        }
    }
}

/// The identity provider of one org.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Idp {
    pub entity_id: String,
    pub sso_url: String,
    /// The signing certificate as samlify reads it back from the generated
    /// metadata: base64 body only. `None` when the org stores none.
    signing_cert: Option<String>,
}

impl Idp {
    /// `buildIdp`: entity id defaults to `urn:idp` only when unset.
    ///
    /// # Errors
    /// `ERR_INVALID_CERTIFICATE` when the stored certificate is not base64
    /// once PEM armour and white space are removed (samlify throws while
    /// building the metadata).
    pub fn from_config(cfg: &OrgSamlConfig) -> SResult<Self> {
        let signing_cert = match &cfg.saml_x509_cert {
            None => None,
            Some(c) => Some(certificate_body(c)?),
        };
        Ok(Self {
            entity_id: cfg
                .saml_entity_id
                .clone()
                .unwrap_or_else(|| "urn:idp".to_owned()),
            sso_url: cfg.saml_sso_url.clone().unwrap_or_default(),
            signing_cert,
        })
    }
}

/// A JS value as samlify's extractor leaves it: one string, or a list when
/// several nodes matched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JsValue {
    Str(String),
    List(Vec<String>),
}

impl JsValue {
    /// `String(value)`: a list joins with `,`.
    #[must_use]
    pub fn to_js_string(&self) -> String {
        match self {
            Self::Str(s) => s.clone(),
            Self::List(v) => v.join(","),
        }
    }

    fn concat(self, other: Self) -> Self {
        let mut v = match self {
            Self::Str(s) => vec![s],
            Self::List(v) => v,
        };
        match other {
            Self::Str(s) => v.push(s),
            Self::List(o) => v.extend(o),
        }
        Self::List(v)
    }
}

/// What the route uses from a verified login response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoginResponse {
    pub issuer: String,
    pub name_id: Option<JsValue>,
    /// `AttributeStatement/Attribute` by `Name`, in first-seen order;
    /// repeated names are concatenated as samlify's `zipObject` does.
    pub attributes: Vec<(String, JsValue)>,
}

impl LoginResponse {
    fn attr(&self, name: &str) -> Option<&JsValue> {
        self.attributes
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v)
    }
}

/// `mapAttr` field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Field {
    Username,
    Email,
}

/// `mapAttr(extracted, attributeMap, field)`.
#[must_use]
pub fn map_attr(
    resp: &LoginResponse,
    attribute_map: &Map<String, Value>,
    field: Field,
) -> Option<String> {
    let key = match field {
        Field::Username => "username",
        Field::Email => "email",
    };
    if let Some(explicit) = attribute_map.get(key).filter(|v| js_truthy(v))
        && let Some(v) = resp.attr(&js_value_string(explicit))
    {
        return Some(v.to_js_string());
    }
    let defaults: &[&str] = match field {
        Field::Username => &[
            "username",
            "userName",
            "uid",
            "urn:oid:0.9.2342.19200300.100.1.1",
        ],
        Field::Email => &[
            "email",
            "mail",
            "urn:oid:0.9.2342.19200300.100.1.3",
            "http://schemas.xmlsoap.org/ws/2005/05/identity/claims/emailaddress",
        ],
    };
    let found = defaults
        .iter()
        .find_map(|k| resp.attr(k))
        .or(if field == Field::Username {
            resp.name_id.as_ref()
        } else {
            None
        })
        .map(JsValue::to_js_string)
        .unwrap_or_default();
    (!found.is_empty()).then_some(found)
}

/// The ACS redirect target: a same-origin path, else `/`.
#[must_use]
pub fn safe_relay_state(relay: Option<&str>) -> &str {
    match relay {
        Some(r) if r.starts_with('/') && !r.starts_with("//") => r,
        _ => "/",
    }
}

const METADATA_NS: &str = "urn:oasis:names:tc:SAML:2.0:metadata";
const ASSERTION_NS: &str = "urn:oasis:names:tc:SAML:2.0:assertion";
const POST_BINDING: &str = "urn:oasis:names:tc:SAML:2.0:bindings:HTTP-POST";
const EMAIL_FORMAT: &str = "urn:oasis:names:tc:SAML:1.1:nameid-format:emailAddress";

/// Escapes `& " ' < >` as the `xml` and `xml-escape` packages do; `braces`
/// adds samlify's `{`/`}` escaping for values rendered into templates.
fn escape_xml(s: &str, braces: bool) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '{' if braces => out.push_str("&#123;"),
            '}' if braces => out.push_str("&#125;"),
            _ => out.push(c),
        }
    }
    out
}

/// samlify reads entity ids and endpoints back from the metadata XML it
/// generated; the XML parser normalises line ends and white space in
/// attribute values.
fn metadata_attr(v: &str) -> String {
    v.replace("\r\n", " ").replace(['\t', '\n', '\r'], " ")
}

/// `encodeURIComponent` for base64 text (only `+`, `/`, `=` need escaping).
fn encode_base64_component(b64: &str) -> String {
    b64.replace('+', "%2B")
        .replace('/', "%2F")
        .replace('=', "%3D")
}

impl Sp {
    /// `sp.getMetadata()`: the SP metadata XML samlify generates for the
    /// route's options (no signing cert, one POST ACS, email `NameID` format,
    /// `WantAssertionsSigned="true"`).
    #[must_use]
    pub fn metadata_xml(&self) -> String {
        format!(
            "<EntityDescriptor entityID=\"{}\" xmlns=\"{METADATA_NS}\" xmlns:assertion=\"{ASSERTION_NS}\" xmlns:ds=\"{DSIG_NS}\">\
<SPSSODescriptor AuthnRequestsSigned=\"false\" WantAssertionsSigned=\"true\" protocolSupportEnumeration=\"{PROTOCOL_NS}\">\
<NameIDFormat>{EMAIL_FORMAT}</NameIDFormat>\
<AssertionConsumerService index=\"0\" Binding=\"{POST_BINDING}\" Location=\"{}\"></AssertionConsumerService>\
</SPSSODescriptor></EntityDescriptor>",
            escape_xml(&self.entity_id, false),
            escape_xml(&self.acs_url, false),
        )
    }

    /// `sp.createLoginRequest(idp, 'redirect').context`: the `IdP` SSO URL
    /// with `SAMLRequest` = raw-deflated, base64, URI-encoded `AuthnRequest`
    /// (unsigned, no `RelayState`). `id` is samlify's `generateID()`
    /// (`_` + UUID v4) and `issue_instant` its `new Date().toISOString()`;
    /// the caller supplies both so the output is deterministic.
    ///
    /// The deflate stream is not byte-identical to zlib's; it inflates to
    /// the same `AuthnRequest`.
    ///
    /// # Errors
    /// `ERR_NO_REDIRECT_SSO_ENDPOINT` when the org stores no SSO URL;
    /// `ERR_DEFLATE` if compression fails (an in-memory write; not expected).
    pub fn login_request_redirect_url(
        &self,
        idp: &Idp,
        id: &str,
        issue_instant: &str,
    ) -> SResult<String> {
        use base64::Engine as _;
        use std::io::Write as _;

        let base = metadata_attr(&idp.sso_url);
        if base.is_empty() {
            return fail("ERR_NO_REDIRECT_SSO_ENDPOINT");
        }
        let v = |s: &str| escape_xml(s, true);
        let request = format!(
            "<samlp:AuthnRequest xmlns:samlp=\"{PROTOCOL_NS}\" xmlns:saml=\"{ASSERTION_NS}\" ID=\"{}\" Version=\"2.0\" IssueInstant=\"{}\" Destination=\"{}\" ProtocolBinding=\"{POST_BINDING}\" AssertionConsumerServiceURL=\"{}\">\
<saml:Issuer>{}</saml:Issuer><samlp:NameIDPolicy Format=\"{EMAIL_FORMAT}\" AllowCreate=\"true\"/></samlp:AuthnRequest>",
            v(id),
            v(issue_instant),
            v(&base),
            v(&metadata_attr(&self.acs_url)),
            v(&metadata_attr(&self.entity_id)),
        );
        let mut enc =
            flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
        let deflated = enc
            .write_all(request.as_bytes())
            .and_then(|()| enc.finish())
            .map_err(|_| SamlError("ERR_DEFLATE".to_owned()))?;
        let saml_request =
            encode_base64_component(&base64::engine::general_purpose::STANDARD.encode(deflated));
        // `url.parse(base).query` (text after `?`, before `#`) decides the
        // separator, as in samlify's `buildRedirectURL`.
        let before_hash = base.split('#').next().unwrap_or_default();
        let has_query = before_hash
            .split_once('?')
            .is_some_and(|(_, q)| !q.is_empty());
        let sep = if has_query { '&' } else { '?' };
        Ok(format!("{base}{sep}SAMLRequest={saml_request}"))
    }
}

/// `sp.parseLoginResponse(idp, 'post', { body: { SAMLResponse } })`.
/// `now_ms` is the current time in Unix milliseconds.
///
/// # Errors
/// [`SamlError`] with samlify's code for every refusal.
#[allow(clippy::too_many_lines)] // samlify's checks in its order
pub fn parse_login_response(
    saml_response: Option<&str>,
    sp: &Sp,
    idp: &Idp,
    now_ms: i64,
) -> SResult<LoginResponse> {
    let Some(encoded) = saml_response else {
        return fail("ERR_MISSING_SAML_RESPONSE");
    };
    let xml = String::from_utf8_lossy(&node_base64_decode(encoded)).into_owned();
    let doc = Doc::parse(&xml).map_err(SamlError)?;
    let root = doc.root;
    let root_el = doc
        .el(root)
        .ok_or_else(|| SamlError("ERR_UNEXPECTED_MESSAGE_TYPE".into()))?;
    if root_el.ns.as_deref() != Some(PROTOCOL_NS) || root_el.local != "Response" {
        return fail("ERR_UNEXPECTED_MESSAGE_TYPE");
    }
    check_status(&doc)?;

    let (signed, assertion) = verify_signature(&doc, idp)?;
    let assertion = assertion.ok_or_else(|| SamlError("ERR_EMPTY_ASSERTION".into()))?;
    let a = &signed;

    let message_signed = !doc.children_named(root, "Signature").is_empty();
    let issuer = single_text(a, &a.path(assertion, &["Issuer"]));
    if issuer.as_ref() != Some(&JsValue::Str(idp.entity_id.clone())) {
        return fail("ERR_UNMATCH_ISSUER");
    }

    // Audience: every AudienceRestriction lists the SP, and there is one.
    let restrictions = a.path(assertion, &["Conditions", "AudienceRestriction"]);
    let audience_ok = !restrictions.is_empty()
        && restrictions.iter().all(
            |&r| match single_text(a, &a.children_named(r, "Audience")) {
                Some(JsValue::Str(s)) => s == sp.entity_id,
                Some(JsValue::List(v)) => v.contains(&sp.entity_id),
                None => false,
            },
        );
    if !audience_ok {
        return fail("ERR_AUDIENCE_MISMATCH");
    }
    let destination = doc.attr(root, "Destination").filter(|d| !d.is_empty());
    if destination.is_some_and(|d| d != sp.acs_url) {
        return fail("ERR_RECIPIENT_MISMATCH");
    }

    // Conditions: one element gives an object; none or several give an
    // array whose `notBefore`/`notOnOrAfter` are undefined (samlify).
    let conditions = a.path(assertion, &["Conditions"]);
    let condition = (conditions.len() == 1).then(|| conditions[0]);
    let cond_attr = |name: &str| {
        condition
            .and_then(|c| a.attr(c, name))
            .filter(|v| !v.is_empty())
    };

    check_bearer(
        a,
        assertion,
        sp,
        cond_attr("NotOnOrAfter").is_some(),
        now_ms,
    )?;
    check_in_response_to(&doc, a, assertion, message_signed)?;

    for statement in a.path(assertion, &["AuthnStatement"]) {
        if let Some(end) = a
            .attr(statement, "SessionNotOnOrAfter")
            .filter(|v| !v.is_empty())
            && !verify_time(None, Some(end), now_ms)
        {
            return fail("ERR_EXPIRED_SESSION");
        }
    }
    if !verify_time(cond_attr("NotBefore"), cond_attr("NotOnOrAfter"), now_ms) {
        return fail("ERR_SUBJECT_UNCONFIRMED");
    }

    let name_id = single_text(a, &a.path(assertion, &["Subject", "NameID"]));
    let mut attributes: Vec<(String, JsValue)> = Vec::new();
    let nodes = a.path(assertion, &["AttributeStatement", "Attribute"]);
    // samlify zips the list of `Name` values with the list of all Attribute
    // nodes by index.
    let names: Vec<&str> = nodes.iter().filter_map(|&n| a.attr(n, "Name")).collect();
    for (i, name) in names.iter().enumerate() {
        let values: Vec<String> = a
            .children_named(nodes[i], "AttributeValue")
            .into_iter()
            .filter_map(|v| a.text_value(v))
            .collect();
        let value = if values.len() == 1 {
            JsValue::Str(values.into_iter().next().unwrap_or_default())
        } else {
            JsValue::List(values)
        };
        match attributes.iter_mut().find(|(k, _)| k == name) {
            Some(slot) => {
                slot.1 = std::mem::replace(&mut slot.1, JsValue::List(Vec::new())).concat(value);
            }
            None => attributes.push(((*name).to_owned(), value)),
        }
    }
    Ok(LoginResponse {
        issuer: idp.entity_id.clone(),
        name_id,
        attributes,
    })
}

/// samlify's extractor for a text field: one node gives its text (or `''`),
/// several give their non-empty texts, none gives `null`.
fn single_text(doc: &Doc, nodes: &[NodeId]) -> Option<JsValue> {
    match nodes {
        [] => None,
        [one] => Some(JsValue::Str(doc.text_value(*one).unwrap_or_default())),
        many => Some(JsValue::List(
            many.iter().filter_map(|&n| doc.text_value(n)).collect(),
        )),
    }
}

fn check_status(doc: &Doc) -> SResult<()> {
    let codes = doc.path(doc.root, &["Status", "StatusCode"]);
    let top = codes.iter().find_map(|&c| doc.attr(c, "Value"));
    match top {
        Some(STATUS_SUCCESS) => Ok(()),
        None | Some("") => fail("ERR_UNDEFINED_STATUS"),
        Some(top) => {
            let second = doc
                .path(doc.root, &["Status", "StatusCode", "StatusCode"])
                .iter()
                .find_map(|&c| doc.attr(c, "Value"))
                .unwrap_or("undefined");
            fail(format!(
                "ERR_FAILED_STATUS with top tier code: {top}, second tier code: {second}"
            ))
        }
    }
}

/// `checkBearerConfirmation`.
fn check_bearer(
    a: &Doc,
    assertion: NodeId,
    sp: &Sp,
    conditions_expiry: bool,
    now_ms: i64,
) -> SResult<()> {
    let confirmations: Vec<Option<NodeId>> = a
        .path(assertion, &["Subject", "SubjectConfirmation"])
        .into_iter()
        .filter(|&c| a.attr(c, "Method") == Some(BEARER))
        .map(|c| {
            a.children_named(c, "SubjectConfirmationData")
                .first()
                .copied()
        })
        .collect();
    if confirmations.is_empty() || confirmations.contains(&None) {
        return fail("ERR_SUBJECT_UNCONFIRMED");
    }
    for data in confirmations.into_iter().flatten() {
        let not_before = a.attr(data, "NotBefore").filter(|v| !v.is_empty());
        let not_on_or_after = a.attr(data, "NotOnOrAfter").filter(|v| !v.is_empty());
        if not_on_or_after.is_none() && !conditions_expiry {
            return fail("ERR_SUBJECT_UNCONFIRMED");
        }
        if (not_before.is_some() || not_on_or_after.is_some())
            && !verify_time(not_before, not_on_or_after, now_ms)
        {
            return fail("ERR_SUBJECT_UNCONFIRMED");
        }
        if let Some(recipient) = a.attr(data, "Recipient").filter(|r| !r.is_empty())
            && recipient != sp.acs_url
        {
            return fail("ERR_RECIPIENT_MISMATCH");
        }
    }
    Ok(())
}

/// `checkInResponseTo` without an expected request id (Node passes none)
/// and without `allowUnsolicitedResponse: false`.
fn check_in_response_to(
    doc: &Doc,
    a: &Doc,
    assertion: NodeId,
    message_signed: bool,
) -> SResult<()> {
    let outer = doc.attr(doc.root, "InResponseTo").filter(|v| !v.is_empty());
    let mut signed: Vec<&str> = Vec::new();
    for data in a.path(
        assertion,
        &["Subject", "SubjectConfirmation", "SubjectConfirmationData"],
    ) {
        if let Some(v) = a.attr(data, "InResponseTo")
            && !signed.contains(&v)
        {
            signed.push(v);
        }
    }
    if signed.len() > 1 || outer.is_some_and(|o| signed.len() == 1 && signed[0] != o) {
        return fail("ERR_INRESPONSETO_MISMATCH");
    }
    if outer.is_some() && signed.is_empty() && !message_signed {
        return fail("ERR_INRESPONSETO_MISMATCH");
    }
    Ok(())
}

/// samlify `verifyTime` with drift `[0, 0]`: no bounds is valid; an
/// unparseable bound fails.
fn verify_time(not_before: Option<&str>, not_on_or_after: Option<&str>, now_ms: i64) -> bool {
    let after = not_before.is_none_or(|nb| js_date_ms(nb).is_some_and(|t| t <= now_ms));
    let before = not_on_or_after.is_none_or(|na| js_date_ms(na).is_some_and(|t| now_ms < t));
    after && before
}

/// `new Date(value).getTime()` for the ISO 8601 forms SAML uses:
/// `YYYY-MM-DD`, `YYYY-MM-DDTHH:mm[:ss[.fff…]]` with `Z` or `±HH:mm`.
// ponytail: a date-time without offset is read as UTC; JS reads it as local
// time. SAML requires UTC (`Z`), and the containers run in UTC.
#[allow(clippy::many_single_char_names)] // date fields
fn js_date_ms(s: &str) -> Option<i64> {
    let num = |t: &str| -> Option<i64> {
        t.bytes()
            .all(|b| b.is_ascii_digit())
            .then(|| t.parse().ok())?
    };
    let (date, time) = s.split_once('T').map_or((s, None), |(d, t)| (d, Some(t)));
    let mut dp = date.splitn(3, '-');
    let (y, mo, d) = (dp.next()?, dp.next()?, dp.next()?);
    if y.len() != 4 || mo.len() != 2 || d.len() != 2 {
        return None;
    }
    let (y, mo, d) = (num(y)?, num(mo)?, num(d)?);
    let days_in_month = [
        31,
        if (y % 4 == 0 && y % 100 != 0) || y % 400 == 0 {
            29
        } else {
            28
        },
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ];
    if !(1..=12).contains(&mo) || d < 1 || d > days_in_month[usize::try_from(mo - 1).ok()?] {
        return None;
    }
    let mut ms = days_from_civil(y, mo, d) * 86_400_000;
    let Some(time) = time else { return Some(ms) };
    let (clock, offset_min) = if let Some(c) = time.strip_suffix('Z') {
        (c, 0)
    } else if let Some(i) = time.rfind(['+', '-']) {
        let (c, off) = time.split_at(i);
        let sign = if off.starts_with('-') { -1 } else { 1 };
        let (oh, om) = off[1..].split_once(':')?;
        if oh.len() != 2 || om.len() != 2 || num(oh)? > 23 || num(om)? > 59 {
            return None;
        }
        (c, sign * (num(oh)? * 60 + num(om)?))
    } else {
        (time, 0)
    };
    let (hms, frac) = clock
        .split_once('.')
        .map_or((clock, None), |(a, b)| (a, Some(b)));
    let mut parts = hms.split(':');
    let h = parts.next().filter(|p| p.len() == 2).and_then(num)?;
    let mi = parts.next().filter(|p| p.len() == 2).and_then(num)?;
    let sec = match parts.next() {
        Some(p) if p.len() == 2 => num(p)?,
        Some(_) => return None,
        None if frac.is_some() => return None,
        None => 0,
    };
    if parts.next().is_some() || h > 24 || mi > 59 || sec > 59 || (h == 24 && (mi, sec) != (0, 0)) {
        return None;
    }
    let millis = match frac {
        None => 0,
        Some(f) if !f.is_empty() && f.bytes().all(|b| b.is_ascii_digit()) => {
            let digits: String = f.chars().chain("000".chars()).take(3).collect();
            num(&digits)?
        }
        Some(_) => return None,
    };
    ms += ((h * 60 + mi - offset_min) * 60 + sec) * 1000 + millis;
    Some(ms)
}

/// Days since 1970-01-01 of a proleptic Gregorian date.
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// samlify `libsaml.verifySignature` with the `IdP` metadata as verifier:
/// returns the signed document (the canonical form of what the first
/// reference covers) and, in it, the authenticated assertion.
fn verify_signature(doc: &Doc, idp: &Idp) -> SResult<(Doc, Option<NodeId>)> {
    let root = doc.root;
    let root_local = doc.el(root).map(|e| e.local.as_str()).unwrap_or_default();
    let mut selection = Vec::new();
    if root_local.contains("Response") || root_local.contains("Request") {
        selection.extend(doc.children_named(root, "Signature"));
    }
    let assertions = if root_local == "Response" {
        doc.children_named(root, "Assertion")
    } else {
        Vec::new()
    };
    for &assertion in &assertions {
        selection.extend(doc.children_named(assertion, "Signature"));
    }
    if root_local.contains("Response") {
        for data in doc.path(
            root,
            &[
                "Assertion",
                "Subject",
                "SubjectConfirmation",
                "SubjectConfirmationData",
            ],
        ) {
            if doc.descendants(data).iter().any(|&n| {
                doc.el(n)
                    .is_some_and(|e| e.local == "Assertion" || e.local == "Signature")
            }) {
                return fail("ERR_POTENTIAL_WRAPPING_ATTACK");
            }
        }
    }
    // Only the first signature is ever checked: samlify returns on it.
    let Some(&signature) = selection.first() else {
        return fail("FAILED_TO_VERIFY_SIGNATURE");
    };
    let trusted = idp
        .signing_cert
        .as_deref()
        .map(normalize_cer_string)
        .filter(|c| !c.trim().is_empty())
        .ok_or_else(|| SamlError("NO_SELECTED_CERTIFICATE".into()))?;
    if let Some(&cert_node) = doc
        .descendants(signature)
        .iter()
        .find(|&&n| doc.el(n).is_some_and(|e| e.local == "X509Certificate"))
    {
        let declared = normalize_cer_string(&doc.text_content(cert_node));
        if declared.trim() != trusted.trim() {
            return fail("ERROR_UNMATCH_CERTIFICATE_DECLARATION_IN_METADATA");
        }
    }
    let rsa_key = rsa_public_key_from_cert(&node_base64_decode(&trusted))?;
    let Some(canonical) = check_xml_signature(doc, signature, &rsa_key)? else {
        return fail("FAILED_TO_VERIFY_SIGNATURE");
    };
    let signed = Doc::parse(&canonical).map_err(SamlError)?;
    let signed_root = signed.root;
    let enveloping = doc
        .parent(signature)
        .and_then(|p| doc.el(p).map(|e| (p, e)));
    let wrapped = match (enveloping, signed.el(signed_root)) {
        (Some((p, pe)), Some(se)) => {
            let id = signed.attr(signed_root, "ID").filter(|v| !v.is_empty());
            id.is_none() || id != doc.attr(p, "ID") || se.local != pe.local || se.ns != pe.ns
        }
        _ => true,
    };
    if wrapped {
        return fail("ERR_POTENTIAL_WRAPPING_ATTACK");
    }
    let local = signed
        .el(signed_root)
        .map(|e| e.local.clone())
        .unwrap_or_default();
    let assertion = match local.as_str() {
        "Response" => {
            let found = signed.children_named(signed_root, "Assertion");
            // A single EncryptedAssertion leaves samlify with the whole
            // response as "assertion"; nothing is read from it and the
            // issuer check fails. Encryption is off for this SP.
            if found.len() == 1 {
                Some(found[0])
            } else if signed
                .children_named(signed_root, "EncryptedAssertion")
                .is_empty()
            {
                None
            } else {
                return fail("ERR_UNMATCH_ISSUER");
            }
        }
        "Assertion" => Some(signed_root),
        _ => None,
    };
    Ok((signed, assertion))
}

/// xml-crypto `SignedXml.checkSignature` with `publicCert` set: core
/// validation of every reference, then the signature over the canonical
/// `SignedInfo`. Returns the canonical XML of the first reference, `None`
/// when a digest does not match, and xml-crypto's error when the signature
/// value does not.
#[allow(clippy::too_many_lines)] // xml-crypto's validation steps in order
fn check_xml_signature(doc: &Doc, signature: NodeId, rsa_key: &[u8]) -> SResult<Option<String>> {
    let first_attr = |local: &str| -> Option<String> {
        doc.descendants(signature)
            .into_iter()
            .filter(|&n| doc.el(n).is_some_and(|e| e.local == local))
            .find_map(|n| {
                doc.el(n)?
                    .attrs
                    .iter()
                    .find(|a| a.qname == "Algorithm")
                    .map(|a| a.value.clone())
            })
    };
    let c14n_alg = first_attr("CanonicalizationMethod").ok_or_else(|| {
        SamlError("could not find CanonicalizationMethod/@Algorithm element".into())
    })?;
    let sig_alg = first_attr("SignatureMethod")
        .ok_or_else(|| SamlError("signatureAlgorithm is required".into()))?;
    let signed_info = doc.children_named(signature, "SignedInfo");
    let [signed_info] = signed_info[..] else {
        return fail(
            "could not get canonicalized signed info for a signature that does not contain exactly one SignedInfo node",
        );
    };
    let signature_value = doc
        .children_named(signature, "SignatureValue")
        .first()
        .map(|&n| doc.text_content(n).replace(['\t', '\n', '\r', ' '], ""))
        .unwrap_or_default();
    // `findLoadedSignature`: two signatures with the same value are refused.
    let value_bytes = node_base64_decode(&signature_value);
    if !value_bytes.is_empty() {
        let same = doc
            .descendants(doc.root)
            .into_iter()
            .chain(std::iter::once(doc.root))
            .filter(|&n| {
                doc.el(n)
                    .is_some_and(|e| e.local == "Signature" && e.ns.as_deref() == Some(DSIG_NS))
            })
            .filter(|&n| {
                doc.children_named(n, "SignatureValue")
                    .first()
                    .is_some_and(|&v| {
                        node_base64_decode(
                            &doc.text_content(v).replace(['\t', '\n', '\r', ' '], ""),
                        ) == value_bytes
                    })
            })
            .count();
        if same > 1 {
            return fail(
                "Cannot validate a document which contains multiple Signature elements with the same SignatureValue, in order to prevent signature wrapping attack.",
            );
        }
    }

    // Canonical SignedInfo; its own CanonicalizationMethod may carry a
    // PrefixList.
    let si_prefixes = doc
        .children_named(signed_info, "CanonicalizationMethod")
        .first()
        .and_then(|&m| {
            doc.children_named(m, "InclusiveNamespaces")
                .first()
                .copied()
        })
        .and_then(|n| doc.attr(n, "PrefixList"))
        .map(|p| p.split(' ').map(str::to_owned).collect::<Vec<_>>())
        .unwrap_or_default();
    let with_comments = match c14n_alg.as_str() {
        EXC_C14N => false,
        EXC_C14N_COMMENTS => true,
        // ponytail: inclusive C14N 1.0 is not ported; SAML IdPs sign with
        // exclusive C14N. Port xml-crypto's C14nCanonicalization if one
        // does not.
        other => {
            return fail(format!(
                "canonicalization algorithm '{other}' is not supported"
            ));
        }
    };
    let signed_info_canon = doc.exc_c14n(
        signed_info,
        &C14n {
            with_comments,
            prefix_list: &si_prefixes,
            skip: None,
        },
    );

    let si = Doc::parse(&signed_info_canon).map_err(SamlError)?;
    let references = si.children_named(si.root, "Reference");
    if references.is_empty() {
        return fail("could not find any Reference elements");
    }
    let mut canon_refs = Vec::new();
    for reference in references {
        match validate_reference(doc, &si, reference, signature)? {
            Some(c) => canon_refs.push(c),
            None => return Ok(None),
        }
    }

    let params: &dyn signature::VerificationAlgorithm = match sig_alg.as_str() {
        "http://www.w3.org/2000/09/xmldsig#rsa-sha1" => {
            &signature::RSA_PKCS1_1024_8192_SHA1_FOR_LEGACY_USE_ONLY
        }
        "http://www.w3.org/2001/04/xmldsig-more#rsa-sha256" => {
            &signature::RSA_PKCS1_1024_8192_SHA256_FOR_LEGACY_USE_ONLY
        }
        "http://www.w3.org/2001/04/xmldsig-more#rsa-sha512" => {
            &signature::RSA_PKCS1_1024_8192_SHA512_FOR_LEGACY_USE_ONLY
        }
        "http://www.w3.org/2007/05/xmldsig-more#sha256-rsa-MGF1" => {
            &signature::RSA_PSS_2048_8192_SHA256
        }
        other => return fail(format!("signature algorithm '{other}' is not supported")),
    };
    if UnparsedPublicKey::new(params, rsa_key)
        .verify(signed_info_canon.as_bytes(), &value_bytes)
        .is_err()
    {
        return fail(format!(
            "invalid signature: the signature value {signature_value} is incorrect"
        ));
    }
    Ok(canon_refs.into_iter().next())
}

/// `loadReference` + `validateReference` for one `Reference` of the
/// canonical `SignedInfo`.
#[allow(clippy::too_many_lines)] // loadReference + validateReference
fn validate_reference(
    doc: &Doc,
    si: &Doc,
    reference: NodeId,
    signature: NodeId,
) -> SResult<Option<String>> {
    let algorithm = |n: NodeId| {
        si.el(n)
            .and_then(|e| e.attrs.iter().find(|a| a.local == "Algorithm"))
            .map(|a| a.value.clone())
    };
    let digest_alg = si
        .children_named(reference, "DigestMethod")
        .first()
        .and_then(|&m| algorithm(m))
        .ok_or_else(|| SamlError("could not find DigestMethod in reference".into()))?;
    let digest_values = si.children_named(reference, "DigestValue");
    let [digest_value] = digest_values[..] else {
        return fail("could not load reference: expected exactly one DigestValue");
    };
    let digest_value = si.text_content(digest_value);
    if digest_value.is_empty() {
        return fail("could not find the value of DigestValue");
    }
    let mut transforms = Vec::new();
    let mut prefix_lists = Vec::new();
    if let Some(&ts) = si.children_named(reference, "Transforms").first() {
        for t in si.children_named(ts, "Transform") {
            if let Some(alg) = algorithm(t) {
                transforms.push(alg);
                prefix_lists.push(
                    si.children_named(t, "InclusiveNamespaces")
                        .iter()
                        .filter_map(|&n| si.attr(n, "PrefixList"))
                        .flat_map(|p| {
                            p.split([' ', '\t', '\r', '\n'])
                                .filter(|v| !v.is_empty())
                                .map(str::to_owned)
                        })
                        .collect::<Vec<_>>(),
                );
            }
        }
    }
    if transforms.last().is_none_or(|t| t == ENVELOPED) {
        // xml-crypto appends inclusive C14N here.
        return fail(
            "canonicalization algorithm 'http://www.w3.org/TR/2001/REC-xml-c14n-20010315' is not supported",
        );
    }

    let uri = si.attr(reference, "URI").unwrap_or_default();
    let id = uri.strip_prefix('#').unwrap_or(uri);
    let target = if id.is_empty() {
        doc.root
    } else {
        if id.contains('\'') {
            return fail("Cannot validate a uri with quotes inside it");
        }
        let mut found = None;
        let mut count = 0;
        let all: Vec<NodeId> = std::iter::once(doc.root)
            .chain(doc.descendants(doc.root))
            .collect();
        for name in ["Id", "ID", "id"] {
            for &n in &all {
                // `//*[@*[local-name(.)='ID']='…']` counts elements.
                if doc
                    .el(n)
                    .is_some_and(|e| e.attrs.iter().any(|a| a.local == name && a.value == id))
                {
                    count += 1;
                    found.get_or_insert(n);
                }
            }
            if count > 1 {
                return fail(
                    "Cannot validate a document which contains multiple elements with the same value for the ID / Id / Id attributes, in order to prevent signature wrapping attack.",
                );
            }
        }
        match found {
            Some(n) => n,
            None => return Ok(None),
        }
    };

    let mut skip = None;
    let mut canonical = None;
    for (i, t) in transforms.iter().enumerate() {
        if canonical.is_some() {
            // ponytail: a transform after canonicalization would re-parse
            // octets; no SAML IdP emits that. Port parseTransformInput then.
            return fail(format!(
                "canonicalization algorithm '{t}' is not supported after canonicalization"
            ));
        }
        match t.as_str() {
            ENVELOPED => {
                if doc.is_descendant_of(signature, target) {
                    skip = Some(signature);
                }
            }
            EXC_C14N | EXC_C14N_COMMENTS => {
                // Same-document references are dereferenced without comments.
                canonical = Some(doc.exc_c14n(
                    target,
                    &C14n {
                        with_comments: false,
                        prefix_list: &prefix_lists[i],
                        skip,
                    },
                ));
            }
            other => {
                return fail(format!(
                    "canonicalization algorithm '{other}' is not supported"
                ));
            }
        }
    }
    let canonical = canonical.unwrap_or_default();
    let digest = match digest_alg.as_str() {
        "http://www.w3.org/2000/09/xmldsig#sha1" => Sha1::digest(canonical.as_bytes()).to_vec(),
        "http://www.w3.org/2001/04/xmlenc#sha256" => Sha256::digest(canonical.as_bytes()).to_vec(),
        "http://www.w3.org/2001/04/xmlenc#sha512" => Sha512::digest(canonical.as_bytes()).to_vec(),
        other => return fail(format!("hash algorithm '{other}' is not supported")),
    };
    Ok((digest == node_base64_decode(&digest_value)).then_some(canonical))
}

/// samlify `normalizeCerString`: PEM armour, CR/LF, spaces and tabs removed.
fn normalize_cer_string(s: &str) -> String {
    s.replace(['\n', '\r'], "")
        .replacen("-----BEGIN CERTIFICATE-----", "", 1)
        .replacen("-----END CERTIFICATE-----", "", 1)
        .replace([' ', '\t'], "")
}

/// samlify `toCertificateBody`.
fn certificate_body(s: &str) -> SResult<String> {
    let body: String = normalize_cer_string(s)
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    let data = body.trim_end_matches('=');
    let ok = !data.is_empty()
        && body.len() - data.len() <= 2
        && data
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'/');
    if ok {
        Ok(body)
    } else {
        fail("ERR_INVALID_CERTIFICATE")
    }
}

/// The PKCS#1 `RSAPublicKey` inside an X.509 certificate's
/// `SubjectPublicKeyInfo`. Validity dates are not checked, as in Node.
// ponytail: RSA only. Node's `createVerify('RSA-SHA256')` would also accept
// an EC key; no SAML IdP signs that way.
fn rsa_public_key_from_cert(der: &[u8]) -> SResult<Vec<u8>> {
    const RSA_OID: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x01];
    let bad = || SamlError("ERR_INVALID_CERTIFICATE".into());
    let (cert, _) = der_take(der, 0x30).ok_or_else(bad)?;
    let (mut tbs, _) = der_take(cert, 0x30).ok_or_else(bad)?;
    if let Some((_, rest)) = der_take(tbs, 0xa0) {
        tbs = rest;
    }
    let (_, rest) = der_take(tbs, 0x02).ok_or_else(bad)?; // serial
    let mut rest = rest;
    for _ in 0..4 {
        // signature algorithm, issuer, validity, subject
        rest = der_take(rest, 0x30).ok_or_else(bad)?.1;
    }
    let (spki, _) = der_take(rest, 0x30).ok_or_else(bad)?;
    let (alg, rest) = der_take(spki, 0x30).ok_or_else(bad)?;
    let (oid, _) = der_take(alg, 0x06).ok_or_else(bad)?;
    if oid != RSA_OID {
        return fail("ERR_UNSUPPORTED_CERTIFICATE_KEY");
    }
    let (bits, _) = der_take(rest, 0x03).ok_or_else(bad)?;
    match bits.split_first() {
        Some((0, key)) => Ok(key.to_vec()),
        _ => Err(bad()),
    }
}

/// JS truthiness of a JSON value.
fn js_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Value::String(s) => !s.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

/// JS `String(value)` for a JSON value used as a property key.
fn js_value_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Array(a) => a
            .iter()
            .map(|x| {
                if x.is_null() {
                    String::new()
                } else {
                    js_value_string(x)
                }
            })
            .collect::<Vec<_>>()
            .join(","),
        Value::Object(_) => "[object Object]".to_owned(),
        Value::Number(n) => n.as_i64().map_or_else(|| n.to_string(), |i| i.to_string()),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn js_dates() {
        assert_eq!(js_date_ms("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(js_date_ms("1970-01-01"), Some(0));
        assert_eq!(
            js_date_ms("2026-01-01T00:00:00.123456Z"),
            Some(1_767_225_600_123)
        );
        assert_eq!(
            js_date_ms("2026-01-01T01:00:00+01:00"),
            Some(1_767_225_600_000)
        );
        assert_eq!(
            js_date_ms("2024-02-29T23:59:59.5Z"),
            Some(1_709_251_199_500)
        );
        assert_eq!(js_date_ms("2023-02-29T00:00:00Z"), None);
        assert_eq!(js_date_ms("2026-01-01T00:00Z"), Some(1_767_225_600_000));
        assert_eq!(js_date_ms("not a date"), None);
        assert_eq!(js_date_ms(""), None);
    }

    #[test]
    fn time_window_is_inclusive_start_exclusive_end() {
        let t = 1_767_225_600_000;
        let nb = Some("2026-01-01T00:00:00Z");
        let na = Some("2026-01-01T00:05:00Z");
        assert!(verify_time(nb, na, t));
        assert!(!verify_time(nb, na, t - 1));
        assert!(verify_time(nb, na, t + 299_999));
        assert!(!verify_time(nb, na, t + 300_000));
        assert!(verify_time(None, None, 0));
        assert!(!verify_time(Some("garbage"), None, t));
    }

    #[test]
    fn sp_urls_and_relay_state() {
        let sp = Sp::for_org(None, Some("octi.example"), "acme");
        assert_eq!(sp.entity_id, "https://octi.example/api/saml/acme/metadata");
        assert_eq!(sp.acs_url, "https://octi.example/api/saml/acme/acs");
        assert_eq!(
            Sp::for_org(None, None, "a").acs_url,
            "http://localhost:3005/api/saml/a/acs"
        );
        assert_eq!(
            Sp::for_org(Some("http://x"), Some("h"), "a").entity_id,
            "http://x/api/saml/a/metadata"
        );
        assert_eq!(safe_relay_state(Some("/x?y")), "/x?y");
        assert_eq!(safe_relay_state(Some("//evil")), "/");
        assert_eq!(safe_relay_state(Some("https://evil")), "/");
        assert_eq!(safe_relay_state(None), "/");
    }

    #[test]
    fn map_attr_follows_node() {
        let resp = LoginResponse {
            issuer: "i".into(),
            name_id: Some(JsValue::Str("nid".into())),
            attributes: vec![
                ("mail".into(), JsValue::Str("a@b".into())),
                ("groups".into(), JsValue::List(vec!["x".into(), "y".into()])),
                ("empty".into(), JsValue::List(vec![])),
            ],
        };
        let none = Map::new();
        assert_eq!(
            map_attr(&resp, &none, Field::Username).as_deref(),
            Some("nid")
        );
        assert_eq!(map_attr(&resp, &none, Field::Email).as_deref(), Some("a@b"));
        let mut m = Map::new();
        m.insert("username".into(), Value::String("groups".into()));
        assert_eq!(map_attr(&resp, &m, Field::Username).as_deref(), Some("x,y"));
        // `String([])` is '' and is returned as is; the route refuses it.
        m.insert("username".into(), Value::String("empty".into()));
        assert_eq!(map_attr(&resp, &m, Field::Username).as_deref(), Some(""));
        m.insert("username".into(), Value::String("missing".into()));
        assert_eq!(map_attr(&resp, &m, Field::Username).as_deref(), Some("nid"));
    }

    #[test]
    fn certificate_bodies() {
        assert_eq!(
            certificate_body(
                "-----BEGIN CERTIFICATE-----\nQUJD\nRA==\n-----END CERTIFICATE-----\n"
            )
            .unwrap(),
            "QUJDRA=="
        );
        assert!(certificate_body("not base64!").is_err());
        assert!(certificate_body("").is_err());
    }
}
