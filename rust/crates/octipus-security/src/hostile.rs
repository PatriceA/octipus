//! SAML answers reach this before anybody is signed in.

use octipus_hostile::{bytes, check, text};

use crate::passkey;
use crate::xml::{C14n, Doc};

const PIECES: &[&str] = &[
    "<",
    ">",
    "</",
    "/>",
    "<a>",
    "</a>",
    "<a:b>",
    "<a xmlns:a='u'>",
    " xmlns='u'",
    " a='1'",
    "&amp;",
    "&#x0;",
    "&#65;",
    "&x;",
    "<!--",
    "-->",
    "<![CDATA[",
    "]]>",
    "<?p d?>",
    "<!DOCTYPE a [<!ENTITY x 'y'>]>",
    "'",
    "\"",
    "=",
];
const SAMPLE: &str = "<p:Response xmlns:p='urn:oasis:names:tc:SAML:2.0:protocol' ID='r'><p:Status>\
<p:StatusCode Value='urn:oasis:names:tc:SAML:2.0:status:Success'/></p:Status><Assertion \
xmlns='urn:oasis:names:tc:SAML:2.0:assertion' ID='a'><Subject><NameID>x</NameID></Subject>\
</Assertion></p:Response>";

#[test]
fn xml() {
    check(text(PIECES, &[SAMPLE]), |xml| {
        if let Ok(doc) = Doc::parse(&xml) {
            let _ = doc.exc_c14n(doc.root, &C14n::default());
        }
    });
}

#[test]
fn passkeys() {
    check(
        bytes(vec![vec![0xa3, 0x01, 0x02, 0x9f, 0xff], vec![0x81; 40_000]]),
        |b| {
            let _ = passkey::parse_authenticator_data(&b);
            let _ = passkey::unwrap_ec2_signature(&b, 32);
        },
    );
}
