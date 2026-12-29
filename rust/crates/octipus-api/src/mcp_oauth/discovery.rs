//! Where a remote MCP server lets its users sign in: the 401 challenge, the
//! protected resource metadata (RFC 9728) and the authorization server
//! metadata (RFC 8414 or `OpenID` Connect discovery).
//!
//! Every address after the first comes from the server, so it is untrusted:
//! see [`Guard`].

use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use octipus_models::ssrf;
use reqwest::header::WWW_AUTHENTICATE;
use serde_json::{Value, json};
use url::{Host, Url};

const TIMEOUT: Duration = Duration::from_secs(20);
const MAX_BODY: usize = 256 * 1024;

/// Keeps a public MCP server from sending Octipus to addresses in the local
/// network. A server that is itself in the local network may use one there.
pub(super) struct Guard {
    local: bool,
    /// The addresses `local` was decided on. Requests to that host use them, so
    /// a name that answers differently a moment later changes nothing.
    pinned: Option<(String, Vec<IpAddr>)>,
}

/// What was answered: the status and the JSON body (`Null` if it is none).
pub(super) struct Answer {
    pub(super) status: u16,
    pub(super) body: Value,
}

impl Answer {
    pub(super) fn ok(&self) -> bool {
        (200..300).contains(&self.status)
    }

    pub(super) fn text(&self, key: &str) -> Option<&str> {
        self.body
            .get(key)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
    }
}

impl Guard {
    pub(super) async fn of(server: &Url) -> Self {
        let addresses = resolve(server).await;
        Self {
            local: !addresses.is_empty() && addresses.iter().all(|ip| ssrf::is_private_ip(*ip)),
            pinned: server.host_str().map(|h| (h.to_owned(), addresses)),
        }
    }

    /// As decided when the sign-in started.
    pub(super) fn decided(local: bool) -> Self {
        Self {
            local,
            pinned: None,
        }
    }

    pub(super) fn local(&self) -> bool {
        self.local
    }

    /// An address a person or Octipus is sent to: HTTPS, also in the local
    /// network unless the MCP server is there.
    pub(super) fn check(&self, url: &str) -> Result<Url, String> {
        let parsed = Url::parse(url)
            .map_err(|_| format!("The server names an address that is not valid: {url}"))?;
        match parsed.scheme() {
            "https" => Ok(parsed),
            "http" if self.local => Ok(parsed),
            _ => Err(format!(
                "The server names an address that is not protected by HTTPS: {url}"
            )),
        }
    }

    /// Send one request; no redirect is followed.
    async fn open(
        &self,
        method: &str,
        url: &Url,
        headers: &[(&str, &str)],
        body: Option<String>,
    ) -> Result<reqwest::Response, String> {
        if !self.local {
            let request = ssrf::Request {
                method: method.to_owned(),
                headers: headers
                    .iter()
                    .map(|(n, v)| ((*n).to_owned(), (*v).to_owned()))
                    .collect(),
                body: body.map(String::into_bytes),
            };
            return ssrf::fetch_guarded_response(url.as_str(), &request, 0, &ssrf::system_resolve)
                .await;
        }
        let host = url.host_str().unwrap_or_default();
        let addresses = match &self.pinned {
            Some((name, addresses)) if name == host => addresses.clone(),
            _ => resolve(url).await,
        };
        // Cloud machines answer with their credentials there.
        let link_local = |ip: &IpAddr| match ip {
            IpAddr::V4(ip) => ip.is_link_local(),
            IpAddr::V6(ip) => ip.is_unicast_link_local(),
        };
        if addresses.is_empty() || addresses.iter().any(link_local) {
            return Err("the address cannot be used".into());
        }
        let addresses: Vec<SocketAddr> = addresses.iter().map(|ip| (*ip, 0).into()).collect();
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .resolve_to_addrs(host, &addresses)
            .build()
            .map_err(|e| e.to_string())?;
        let method = reqwest::Method::from_bytes(method.as_bytes()).map_err(|e| e.to_string())?;
        let mut request = client.request(method, url.clone());
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        if let Some(body) = body {
            request = request.body(body);
        }
        request.send().await.map_err(|_| "no answer".to_owned())
    }

    /// One request, the answer read up to a limit.
    pub(super) async fn send(
        &self,
        method: &str,
        url: &str,
        headers: &[(&str, &str)],
        body: Option<String>,
    ) -> Result<Answer, String> {
        let url = self.check(url)?;
        let work = async {
            let mut response = self.open(method, &url, headers, body).await?;
            let status = response.status().as_u16();
            let mut bytes = Vec::new();
            while let Some(chunk) = response.chunk().await.map_err(|_| "broken answer")? {
                bytes.extend_from_slice(&chunk);
                if bytes.len() > MAX_BODY {
                    return Err("the answer is too large".to_owned());
                }
            }
            Ok(Answer {
                status,
                body: serde_json::from_slice(&bytes).unwrap_or(Value::Null),
            })
        };
        tokio::time::timeout(TIMEOUT, work)
            .await
            .unwrap_or_else(|_| Err("no answer in time".into()))
            .map_err(|e| {
                let host = url.host_str().unwrap_or_default();
                format!("The request to {host} failed: {e}")
            })
    }

    /// A metadata document, `None` when there is none at that address.
    async fn document(&self, url: &str) -> Result<Option<Answer>, String> {
        let answer = self
            .send("GET", url, &[("accept", "application/json")], None)
            .await?;
        Ok((answer.ok() && answer.body.is_object()).then_some(answer))
    }
}

async fn resolve(url: &Url) -> Vec<IpAddr> {
    match url.host() {
        Some(Host::Ipv4(ip)) => vec![ip.into()],
        Some(Host::Ipv6(ip)) => vec![ip.into()],
        Some(Host::Domain(name)) => ssrf::system_resolve(name.to_owned())
            .await
            .unwrap_or_default(),
        None => Vec::new(),
    }
}

/// A parameter of the `Bearer` challenge in `WWW-Authenticate`.
pub(super) fn challenge(header: &str, wanted: &str) -> Option<String> {
    let mut bearer = false;
    let mut rest = header;
    loop {
        rest = rest.trim_start_matches([' ', '\t', ',']);
        if rest.is_empty() {
            return None;
        }
        let end = rest.find([' ', '\t', ',', '=']).unwrap_or(rest.len());
        let (name, after) = rest.split_at(end);
        let Some(value) = after.trim_start().strip_prefix('=') else {
            bearer = name.eq_ignore_ascii_case("bearer");
            rest = after;
            continue;
        };
        let value = value.trim_start();
        let mut text = String::new();
        rest = if let Some(quoted) = value.strip_prefix('"') {
            let mut chars = quoted.char_indices();
            loop {
                match chars.next() {
                    Some((_, '\\')) => text.extend(chars.next().map(|(_, c)| c)),
                    Some((i, '"')) => break &quoted[i + 1..],
                    Some((_, c)) => text.push(c),
                    None => break "",
                }
            }
        } else {
            let end = value.find([' ', '\t', ',']).unwrap_or(value.len());
            text.push_str(&value[..end]);
            &value[end..]
        };
        if bearer && name.eq_ignore_ascii_case(wanted) && !text.is_empty() {
            return Some(text);
        }
        // A lone `=` would otherwise stop the scan here.
        if name.is_empty() && rest.len() == value.len() {
            return None;
        }
    }
}

/// The sign-in service of an MCP server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SignIn {
    pub(super) issuer: String,
    pub(super) authorize: String,
    pub(super) token: String,
    pub(super) register: Option<String>,
    pub(super) revoke: Option<String>,
    /// The MCP server as the sign-in service knows it (RFC 8707).
    pub(super) resource: String,
    pub(super) scope: Option<String>,
    /// How a client may authenticate at the token endpoint.
    pub(super) methods: Vec<String>,
    /// The answer always names its issuer (RFC 9207).
    pub(super) names_issuer: bool,
    /// A web address can be the client id.
    pub(super) client_documents: bool,
}

fn strings(v: &Value) -> Vec<String> {
    v.as_array()
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// The MCP server's own address as a resource identifier: no fragment, no
/// slash for an empty path.
pub(super) fn resource_of(server: &Url) -> String {
    let mut url = server.clone();
    url.set_fragment(None);
    let text = url.to_string();
    if url.path() == "/" && url.query().is_none() {
        text.trim_end_matches('/').to_owned()
    } else {
        text
    }
}

/// Whether `resource` covers `server`: the same origin and the server's path
/// or one above it. Another resource's tokens must not be asked for.
fn covers(resource: &str, server: &Url) -> bool {
    let Ok(resource) = Url::parse(resource) else {
        return false;
    };
    let base = resource.path().trim_end_matches('/');
    resource.origin() == server.origin()
        && server
            .path()
            .strip_prefix(base)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// `/.well-known/<name>` with the path of `url` behind it.
fn well_known(url: &Url, name: &str) -> String {
    let path = url.path().trim_end_matches('/');
    format!(
        "{}/.well-known/{name}{path}",
        url.origin().ascii_serialization()
    )
}

/// The challenge of a request without a token: `(resource_metadata, scope)`.
async fn probe(
    guard: &Guard,
    server: &Url,
    sse: bool,
) -> Result<(Option<String>, Option<String>), String> {
    let hello = json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
        "protocolVersion": "2024-11-05", "capabilities": {},
        "clientInfo": { "name": "octipus", "version": octipus_core::install::version() } } });
    let headers = [
        ("accept", "application/json, text/event-stream"),
        ("content-type", "application/json"),
    ];
    let request = if sse {
        guard.open("GET", server, &headers[..1], None)
    } else {
        guard.open("POST", server, &headers, Some(hello.to_string()))
    };
    // The headers are enough; an open event stream has no end.
    let response = tokio::time::timeout(TIMEOUT, request)
        .await
        .map_err(|_| "no answer in time".to_owned())
        .and_then(|r| r)
        .map_err(|e| format!("The MCP server cannot be reached: {e}."))?;
    let header = response
        .headers()
        .get_all(WWW_AUTHENTICATE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .collect::<Vec<_>>()
        .join(", ");
    Ok((
        challenge(&header, "resource_metadata"),
        challenge(&header, "scope"),
    ))
}

/// The protected resource metadata, where the server or the standard puts it.
async fn resource_metadata(
    guard: &Guard,
    server: &Url,
    named: Option<String>,
) -> Result<Option<Answer>, String> {
    const NAME: &str = "oauth-protected-resource";
    if let Some(url) = named {
        return guard.document(&url).await;
    }
    let by_path = well_known(server, NAME);
    if let Some(found) = guard.document(&by_path).await? {
        return Ok(Some(found));
    }
    let root = format!(
        "{}/.well-known/{NAME}",
        server.origin().ascii_serialization()
    );
    if root == by_path {
        return Ok(None);
    }
    guard.document(&root).await
}

/// The metadata of `issuer`, in the order the MCP specification gives.
async fn service_metadata(guard: &Guard, issuer: &str) -> Result<Answer, String> {
    let url = guard.check(issuer)?;
    let mut places = vec![
        well_known(&url, "oauth-authorization-server"),
        well_known(&url, "openid-configuration"),
    ];
    if !url.path().trim_matches('/').is_empty() {
        places.push(format!(
            "{}/.well-known/openid-configuration",
            issuer.trim_end_matches('/')
        ));
    }
    let mut mismatch = false;
    for place in places {
        let Some(found) = guard.document(&place).await? else {
            continue;
        };
        // Else one service could pass itself off as another. A slash at the
        // end is the same service; published documents differ in it.
        let named = found.text("issuer").unwrap_or_default();
        if named.trim_end_matches('/') == issuer.trim_end_matches('/') {
            return Ok(found);
        }
        mismatch = true;
    }
    Err(if mismatch {
        format!("The sign-in service at {issuer} describes itself as another one.")
    } else {
        format!("The sign-in service at {issuer} does not describe how to sign in.")
    })
}

/// Find out how to sign in to `server`.
pub(super) async fn discover(guard: &Guard, server: &Url, sse: bool) -> Result<SignIn, String> {
    let (named, asked) = probe(guard, server, sse).await?;
    let metadata = resource_metadata(guard, server, named).await?;
    let own = resource_of(server);
    let (issuer, resource, supported) = match &metadata {
        Some(found) => {
            let resource = found.text("resource").unwrap_or(&own).to_owned();
            if !covers(&resource, server) {
                return Err(format!(
                    "The server describes the sign-in of another address: {resource}"
                ));
            }
            let issuer = strings(&found.body["authorization_servers"])
                .into_iter()
                .next()
                .ok_or("The server does not name a sign-in service.")?;
            (issuer, resource, strings(&found.body["scopes_supported"]))
        }
        // Servers of the first version of the standard are their own service.
        None => (server.origin().ascii_serialization(), own, Vec::new()),
    };
    let service = service_metadata(guard, &issuer).await.map_err(|e| {
        if metadata.is_some() {
            e
        } else {
            "This server offers no sign-in. If it needs a token, enter it as the Authorization header.".into()
        }
    })?;
    if !strings(&service.body["code_challenge_methods_supported"])
        .iter()
        .any(|m| m == "S256")
    {
        return Err(format!(
            "The sign-in service at {issuer} does not support a protected sign-in (PKCE with S256)."
        ));
    }
    let endpoint = |key: &str| -> Result<Option<String>, String> {
        service
            .text(key)
            .map(|url| guard.check(url).map(|_| url.to_owned()))
            .transpose()
    };
    let missing = || format!("The sign-in service at {issuer} does not describe how to sign in.");
    let mut scopes = match asked {
        Some(asked) => asked.split_whitespace().map(str::to_owned).collect(),
        None => supported,
    };
    // Without it many services issue no refresh token.
    if strings(&service.body["scopes_supported"])
        .iter()
        .any(|s| s == "offline_access")
        && !scopes.iter().any(|s| s == "offline_access")
    {
        scopes.push("offline_access".into());
    }
    Ok(SignIn {
        authorize: endpoint("authorization_endpoint")?.ok_or_else(missing)?,
        token: endpoint("token_endpoint")?.ok_or_else(missing)?,
        register: endpoint("registration_endpoint")?,
        revoke: endpoint("revocation_endpoint")?,
        issuer: service.text("issuer").unwrap_or(&issuer).to_owned(),
        resource,
        scope: (!scopes.is_empty()).then(|| scopes.join(" ")),
        methods: strings(&service.body["token_endpoint_auth_methods_supported"]),
        names_issuer: service.body["authorization_response_iss_parameter_supported"] == true,
        client_documents: service.body["client_id_metadata_document_supported"] == true,
    })
}

#[cfg(test)]
mod catalog;

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    fn url(text: &str) -> Url {
        Url::parse(text).unwrap()
    }

    #[test]
    fn a_challenge_is_read_from_the_bearer_scheme_only() {
        let header = r#"Basic realm="a, scope=no", Bearer realm="x\"y", resource_metadata="https://m.example/.well-known/oauth-protected-resource", scope="files:read files:write", error=insufficient_scope"#;
        assert_eq!(
            challenge(header, "resource_metadata").unwrap(),
            "https://m.example/.well-known/oauth-protected-resource"
        );
        assert_eq!(
            challenge(header, "scope").unwrap(),
            "files:read files:write"
        );
        assert_eq!(challenge(header, "error").unwrap(), "insufficient_scope");
        assert_eq!(challenge(header, "realm").unwrap(), "x\"y");
        for odd in [
            "",
            "Bearer",
            "Bearer scope",
            "=",
            "= =",
            "Bearer scope=\"",
            "Digest scope=a",
        ] {
            assert_eq!(challenge(odd, "scope"), None, "{odd}");
        }
    }

    #[test]
    fn a_resource_covers_only_the_server_below_it() {
        let server = url("https://m.example/team/mcp");
        for yes in [
            "https://m.example",
            "https://m.example/",
            "https://M.example/team",
            "https://m.example/team/mcp/",
        ] {
            assert!(covers(yes, &server), "{yes}");
        }
        for no in [
            "https://other.example/team/mcp",
            "http://m.example/team/mcp",
            "https://m.example/tea",
            "https://m.example/team/mcp/x",
            "m.example",
        ] {
            assert!(!covers(no, &server), "{no}");
        }
        assert_eq!(resource_of(&url("https://m.example/")), "https://m.example");
        assert_eq!(
            resource_of(&url("https://m.example/mcp#a")),
            "https://m.example/mcp"
        );
    }

    #[tokio::test]
    async fn a_public_server_cannot_name_a_local_address() {
        let public = Guard::of(&url("https://1.1.1.1/mcp")).await;
        assert!(public.check("http://1.1.1.1/token").is_err());
        assert!(public.check("javascript:alert(1)").is_err());
        for local in [
            "https://127.0.0.1/x",
            "https://localhost/x",
            "https://169.254.169.254/x",
        ] {
            let refused = public.send("GET", local, &[], None).await.err().unwrap();
            assert!(refused.contains("SSRF guard"), "{refused}");
        }
        let local = Guard::of(&url("http://127.0.0.1:1/mcp")).await;
        assert!(local.check("http://127.0.0.1/token").is_ok());
        assert!(local.check("javascript:alert(1)").is_err());
        let metadata = local.send("GET", "http://169.254.169.254/x", &[], None);
        assert!(metadata.await.err().unwrap().contains("cannot be used"));
    }
}
