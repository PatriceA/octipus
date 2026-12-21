//! The egress policy engine (src/security/egress-policy.ts with its shared
//! half src/shared/egress-policy.ts): the operator's `security.egressPolicy`
//! evaluated for one request, and [`PolicyJudge`], the [`EgressJudge`] the
//! git tools are given while a policy is active.
//!
//! Evaluation for `host:port` over `scheme` ([`evaluate_egress`]):
//!
//! 1. The host is put in canonical form ([`canonical_host`]): case, IDN,
//!    percent-escapes, numeric IPv4 forms, IPv6 spelling and a trailing dot
//!    cannot make a name miss a rule. WHATWG host parsing (the `url` crate)
//!    does the decoding, as `new URL()` does in Node.
//! 2. The rules that apply are the global ones, the role's and the tool's.
//! 3. A deny rule that matches wins: the name, or ANY resolved address.
//! 4. Otherwise an allow rule that matches allows: the name, or an address
//!    rule that covers EVERY resolved address.
//! 5. Otherwise the default: the tool's, else the role's, else the global one.
//!
//! Address ranges compare as Node's `BlockList` does, including its
//! cross-family rule: an IPv6 range is checked against an IPv4 address as
//! `::ffff:a.b.c.d`, so `::/0` covers every IPv4 address too.

use std::collections::BTreeMap;
use std::net::{Ipv4Addr, Ipv6Addr, ToSocketAddrs};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::PgPool;

use crate::ToolContext;
use crate::git::{Denial, EgressJudge, EgressTarget};

// ─── The policy (src/shared/egress-policy.ts) ───────────────────────────────

/// One rule; exactly one of `host` and `cidr` is set by a valid policy.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EgressRule {
    /// `allow` or `deny`.
    pub action: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cidr: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ports: Option<Vec<u32>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schemes: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// Rules for one tool or role, added to the global ones.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EgressScope {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<String>,
    #[serde(default)]
    pub rules: Vec<EgressRule>,
}

/// `security.egressPolicy`, as the validated configuration holds it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EgressPolicy {
    #[serde(default = "allow")]
    pub default: String,
    #[serde(default)]
    pub rules: Vec<EgressRule>,
    #[serde(default)]
    pub tools: BTreeMap<String, EgressScope>,
    #[serde(default)]
    pub roles: BTreeMap<String, EgressScope>,
    #[serde(default)]
    pub require_enforcement: bool,
}

fn allow() -> String {
    "allow".into()
}

impl Default for EgressPolicy {
    /// `DEFAULT_EGRESS_POLICY`: no restriction.
    fn default() -> Self {
        Self {
            default: allow(),
            rules: Vec::new(),
            tools: BTreeMap::new(),
            roles: BTreeMap::new(),
            require_enforcement: false,
        }
    }
}

/// `egressPolicyActive`: whether `policy` changes anything.
#[must_use]
pub fn egress_policy_active(policy: &EgressPolicy) -> bool {
    policy.default == "deny"
        || policy.require_enforcement
        || !policy.rules.is_empty()
        || policy
            .tools
            .values()
            .chain(policy.roles.values())
            .any(|s| !s.rules.is_empty() || s.default.as_deref() == Some("deny"))
}

/// JavaScript's `\s` (and what `String.prototype.trim` removes).
fn js_space(c: char) -> bool {
    matches!(
        c,
        '\u{0009}'..='\u{000d}'
            | '\u{0020}'
            | '\u{00a0}'
            | '\u{1680}'
            | '\u{2000}'..='\u{200a}'
            | '\u{2028}'
            | '\u{2029}'
            | '\u{202f}'
            | '\u{205f}'
            | '\u{3000}'
            | '\u{feff}'
    )
}

/// `ipFamily`: 4 for a dotted quad, 6 for an IPv6 address, 0 otherwise.
#[must_use]
pub fn ip_family(value: &str) -> u8 {
    let parts: Vec<&str> = value.split('.').collect();
    if parts.len() == 4
        && parts
            .iter()
            .all(|p| (1..=3).contains(&p.len()) && p.bytes().all(|b| b.is_ascii_digit()))
    {
        return if parts
            .iter()
            .all(|p| p.parse::<u16>().is_ok_and(|n| n <= 255))
        {
            4
        } else {
            0
        };
    }
    if !value.contains(':')
        || !value
            .bytes()
            .all(|b| b.is_ascii_hexdigit() || b == b':' || b == b'.')
    {
        return 0;
    }
    if matches!(
        url::Host::parse(&format!("[{value}]")),
        Ok(url::Host::Ipv6(_))
    ) {
        6
    } else {
        0
    }
}

/// `canonicalHost`: one spelling for every way a host can be written; `None`
/// when it is not a host at all (userinfo, a path, a port, whitespace, an
/// IPv6 zone).
#[must_use]
pub fn canonical_host(raw: &str) -> Option<String> {
    let mut host = raw.trim_matches(js_space);
    if host.is_empty() || host.chars().any(|c| "@/?#\\".contains(c) || js_space(c)) {
        return None;
    }
    if host.len() >= 2 && host.starts_with('[') && host.ends_with(']') {
        host = &host[1..host.len() - 1];
    }
    let v6 = host.contains(':');
    if v6 && host.contains('%') {
        return None;
    }
    let spelled = if v6 {
        format!("http://[{host}]/")
    } else {
        format!("http://{host}/")
    };
    let parsed = url::Url::parse(&spelled).ok()?;
    let parsed = parsed.host_str()?;
    if let Some(inner) = parsed.strip_prefix('[').and_then(|p| p.strip_suffix(']')) {
        return Some(inner.to_owned());
    }
    let parsed = parsed.trim_end_matches('.');
    if parsed.is_empty() || parsed.contains("..") || parsed.starts_with('.') {
        return None;
    }
    Some(parsed.to_owned())
}

/// `ipv6GroupsOf`: an IPv6 address as its eight groups.
#[must_use]
pub fn ipv6_groups_of(address: &str) -> Option<[u16; 8]> {
    let canonical = canonical_host(address)?;
    if ip_family(&canonical) != 6 {
        return None;
    }
    canonical.parse::<Ipv6Addr>().ok().map(|a| a.segments())
}

/// `embeddedIPv4`: the IPv4 host an IPv4-mapped, IPv4-compatible or 6to4
/// address stands for.
#[must_use]
pub fn embedded_ipv4(groups: &[u16; 8]) -> Option<String> {
    let v4 = |hi: u16, lo: u16| {
        let [a, b] = hi.to_be_bytes();
        let [c, d] = lo.to_be_bytes();
        Ipv4Addr::new(a, b, c, d).to_string()
    };
    let zero = |n: usize| groups[..n].iter().all(|g| *g == 0);
    if zero(5) && groups[5] == 0xffff {
        return Some(v4(groups[6], groups[7]));
    }
    if zero(6) && groups[6] != 0 {
        return Some(v4(groups[6], groups[7]));
    }
    (groups[0] == 0x2002).then(|| v4(groups[1], groups[2]))
}

/// `canonicalAddress`: an address as the rules see it (an IPv6 address
/// standing for an IPv4 host as that IPv4).
#[must_use]
pub fn canonical_address(address: &str) -> Option<String> {
    let host = canonical_host(address)?;
    if ip_family(&host) != 6 {
        return Some(host);
    }
    Some(
        ipv6_groups_of(&host)
            .and_then(|g| embedded_ipv4(&g))
            .unwrap_or(host),
    )
}

/// An address range (`BlockList.addSubnet`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Range {
    V4(u32, u32),
    V6(u128, u32),
}

impl Range {
    fn v4(addr: Ipv4Addr, prefix: u32) -> Self {
        Self::V4(u32::from(addr), prefix)
    }

    fn v6(addr: Ipv6Addr, prefix: u32) -> Self {
        Self::V6(u128::from(addr), prefix)
    }

    /// `BlockList.check`: an IPv4 address against an IPv6 range as
    /// `::ffff:a.b.c.d`; an IPv6 address against an IPv4 range only when it
    /// is IPv4-mapped.
    fn check(self, address: &str) -> bool {
        let v4 = ip_family(address) == 4;
        let v6 = !v4 && ip_family(address) == 6;
        match self {
            Self::V4(net, prefix) => {
                let addr = if v4 {
                    address.parse::<Ipv4Addr>().ok()
                } else if v6 {
                    address
                        .parse::<Ipv6Addr>()
                        .ok()
                        .and_then(|a| a.to_ipv4_mapped())
                } else {
                    None
                };
                addr.is_some_and(|a| {
                    same_prefix(u128::from(u32::from(a)), u128::from(net), prefix, 32)
                })
            }
            Self::V6(net, prefix) => {
                let addr = if v4 {
                    address.parse::<Ipv4Addr>().ok().map(|a| a.to_ipv6_mapped())
                } else if v6 {
                    address.parse::<Ipv6Addr>().ok()
                } else {
                    None
                };
                addr.is_some_and(|a| same_prefix(u128::from(a), net, prefix, 128))
            }
        }
    }
}

/// Whether the top `prefix` of `bits` bits of `a` and `b` agree.
fn same_prefix(a: u128, b: u128, prefix: u32, bits: u32) -> bool {
    let shift = bits.saturating_sub(prefix);
    shift >= bits || (a >> shift) == (b >> shift)
}

/// `hostPatternProblem`: why `pattern` is not a host rule (`*`, an exact
/// host or IP literal, or `*.` and a name), `None` when it is one.
#[must_use]
pub fn host_pattern_problem(pattern: &str) -> Option<String> {
    if pattern == "*" {
        return None;
    }
    let rest = pattern.strip_prefix("*.");
    if rest.unwrap_or(pattern).contains('*') {
        return Some(format!(
            "\"{pattern}\": a wildcard is only \"*\" (every host) or a leading \"*.\" (subdomains)"
        ));
    }
    let Some(host) = canonical_host(rest.unwrap_or(pattern)) else {
        return Some(format!("\"{pattern}\" is not a host name or IP address"));
    };
    (rest.is_some() && ip_family(&host) != 0)
        .then(|| format!("\"{pattern}\": an IP address has no subdomains; use a cidr rule"))
}

/// `parseCidr(cidr) !== null`.
#[must_use]
pub fn is_cidr(cidr: &str) -> bool {
    parse_cidr(cidr).is_some()
}

/// `parseCidr`: `203.0.113.0/24`, `2001:db8::/32`; an IPv6 range in the
/// IPv4-mapped, -compatible or 6to4 space as the IPv4 range it stands for.
fn parse_cidr(cidr: &str) -> Option<Range> {
    let (address, prefix) = cidr.trim_matches(js_space).split_once('/')?;
    if address.is_empty()
        || !(1..=3).contains(&prefix.len())
        || !prefix.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let prefix: u32 = prefix.parse().ok()?;
    match ip_family(address) {
        4 if prefix <= 32 => Some(Range::v4(address.parse().ok()?, prefix)),
        6 if prefix <= 128 => {
            let groups = ipv6_groups_of(address)?;
            if let Some(v4) = embedded_ipv4(&groups) {
                let v4: Ipv4Addr = v4.parse().ok()?;
                return if groups[0] == 0x2002 {
                    (prefix >= 16).then(|| Range::v4(v4, (prefix - 16).min(32)))
                } else {
                    (prefix >= 96).then(|| Range::v4(v4, prefix - 96))
                };
            }
            Some(Range::v6(canonical_host(address)?.parse().ok()?, prefix))
        }
        _ => None,
    }
}

/// An address literal as a one-address range (`BlockList.addAddress`).
fn single(ip: &str) -> Option<Range> {
    match ip_family(ip) {
        4 => ip.parse().ok().map(|a| Range::v4(a, 32)),
        6 => ip.parse().ok().map(|a| Range::v6(a, 128)),
        _ => None,
    }
}

// ─── The engine (src/security/egress-policy.ts) ─────────────────────────────

/// The tool call a request belongs to (`EgressSubject`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EgressSubject {
    pub tool: Option<String>,
    pub role: Option<String>,
    /// The spawn chain's roles, root first.
    pub roles: Vec<String>,
}

/// `EgressDecision`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EgressDecision {
    pub allowed: bool,
    /// The canonical host (or the raw one, when it does not parse).
    pub host: String,
    pub port: u32,
    pub scheme: String,
    /// The rule that decided, or `default (deny)` / `default (allow)`.
    pub rule: String,
    /// A name-only check that found no deny: the addresses are still to be checked.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub provisional: bool,
}

enum Matcher {
    Any,
    Name { host: String, wildcard: bool },
    Range(Range),
    Nothing,
}

struct Compiled<'a> {
    rule: &'a EgressRule,
    label: String,
    matcher: Matcher,
}

fn compile<'a>(rule: &'a EgressRule, scope: &str, index: usize) -> Compiled<'a> {
    let matcher = if rule.host.as_deref() == Some("*") {
        Matcher::Any
    } else if let Some(pattern) = &rule.host {
        let rest = pattern.strip_prefix("*.");
        let wildcard = rest.is_some();
        match canonical_host(rest.unwrap_or(pattern)) {
            Some(host) => match canonical_address(&host)
                .filter(|_| !wildcard)
                .and_then(|ip| single(&ip))
            {
                Some(range) => Matcher::Range(range),
                None => Matcher::Name { host, wildcard },
            },
            None => Matcher::Nothing,
        }
    } else {
        rule.cidr
            .as_deref()
            .and_then(parse_cidr)
            .map_or(Matcher::Nothing, Matcher::Range)
    };
    Compiled {
        rule,
        label: describe(rule, scope, index),
        matcher,
    }
}

fn describe(rule: &EgressRule, scope: &str, index: usize) -> String {
    let what = rule
        .host
        .as_deref()
        .or(rule.cidr.as_deref())
        .unwrap_or("undefined");
    let ports = rule.ports.as_ref().map_or(String::new(), |p| {
        let p: Vec<String> = p.iter().map(u32::to_string).collect();
        format!(" ports {}", p.join(","))
    });
    let schemes = rule
        .schemes
        .as_ref()
        .map_or(String::new(), |s| format!(" {}", s.join("/")));
    let note = rule
        .note
        .as_deref()
        .filter(|n| !n.is_empty())
        .map_or(String::new(), |n| format!(": {n}"));
    format!(
        "{scope} rule {} ({} {what}{ports}{schemes}){note}",
        index + 1,
        rule.action
    )
}

impl Compiled<'_> {
    fn is(&self, action: &str) -> bool {
        self.rule.action == action
    }

    fn is_range(&self) -> bool {
        matches!(self.matcher, Matcher::Range(_))
    }

    fn is_name(&self) -> bool {
        matches!(self.matcher, Matcher::Any | Matcher::Name { .. })
    }

    /// `covers`: the rule applies to this port and scheme at all.
    fn covers(&self, target: &EgressTarget) -> bool {
        self.rule
            .ports
            .as_ref()
            .is_none_or(|p| p.contains(&target.port))
            && self
                .rule
                .schemes
                .as_ref()
                .is_none_or(|s| s.iter().any(|s| s == target.scheme))
    }

    /// `matches`: a deny address rule when ANY address is in range, an allow
    /// one only when EVERY address is.
    fn matches(&self, host: &str, target: &EgressTarget, addresses: &[String]) -> bool {
        if !self.covers(target) {
            return false;
        }
        match &self.matcher {
            Matcher::Any => true,
            Matcher::Name {
                host: name,
                wildcard,
            } => {
                ip_family(host) == 0
                    && if *wildcard {
                        host.strip_suffix(name.as_str())
                            .is_some_and(|h| h.ends_with('.'))
                    } else {
                        host == name
                    }
            }
            Matcher::Range(range) if !addresses.is_empty() => {
                if self.is("deny") {
                    addresses.iter().any(|a| range.check(a))
                } else {
                    addresses.iter().all(|a| range.check(a))
                }
            }
            Matcher::Range(_) | Matcher::Nothing => false,
        }
    }
}

/// `subjectRoles`: the agent's own role and every ancestor's, deduplicated.
fn subject_roles(subject: &EgressSubject) -> Vec<&str> {
    let mut roles: Vec<&str> = Vec::new();
    let own = subject.role.as_deref().filter(|r| !r.is_empty());
    for r in subject.roles.iter().map(String::as_str).chain(own) {
        if !roles.contains(&r) {
            roles.push(r);
        }
    }
    roles
}

/// `evaluateEgress`: decide one request. `resolved` is the list of addresses
/// the connection will use; `None` judges the name alone (provisional where
/// an address could still change the answer). Under a chain of roles the
/// request is allowed only when every role allows it.
#[must_use]
pub fn evaluate_egress(
    policy: &EgressPolicy,
    subject: &EgressSubject,
    target: &EgressTarget,
    resolved: Option<&[String]>,
) -> EgressDecision {
    let tool = subject.tool.as_deref();
    let roles = subject_roles(subject);
    if roles.len() <= 1 {
        return evaluate_one(policy, tool, roles.first().copied(), target, resolved);
    }
    let mut provisional = None;
    let mut last = None;
    for role in roles {
        let decision = evaluate_one(policy, tool, Some(role), target, resolved);
        if !decision.allowed {
            return decision;
        }
        if decision.provisional && provisional.is_none() {
            provisional = Some(decision.clone());
        }
        last = Some(decision);
    }
    provisional
        .or(last)
        .unwrap_or_else(|| evaluate_one(policy, tool, None, target, resolved))
}

fn evaluate_one(
    policy: &EgressPolicy,
    tool: Option<&str>,
    role: Option<&str>,
    target: &EgressTarget,
    resolved: Option<&[String]>,
) -> EgressDecision {
    let decision = |allowed: bool, host: &str, rule: &str| EgressDecision {
        allowed,
        host: host.to_owned(),
        port: target.port,
        scheme: target.scheme.to_owned(),
        rule: rule.to_owned(),
        provisional: false,
    };
    let host = match canonical_host(&target.host) {
        Some(h) if (1..=65535).contains(&target.port) => h,
        _ => return decision(false, &target.host, "malformed host or port"),
    };
    let literal = canonical_address(&host).filter(|l| ip_family(l) != 0);
    let addresses: Vec<String> = match (&literal, resolved) {
        (Some(l), _) => vec![l.clone()],
        (None, Some(r)) => {
            let a: Vec<String> = r
                .iter()
                .filter_map(|a| canonical_address(a))
                .filter(|a| ip_family(a) != 0)
                .collect();
            if a.len() != r.len() {
                return decision(false, &host, "malformed resolved address");
            }
            a
        }
        (None, None) => Vec::new(),
    };
    let name_only = literal.is_none() && resolved.is_none();
    let role = role.filter(|r| !r.is_empty());
    let tool = tool.filter(|t| !t.is_empty());
    let role_scope = role.and_then(|r| policy.roles.get(r));
    let tool_scope = tool.and_then(|t| policy.tools.get(t));
    let role_label = format!("role {}", role.unwrap_or_default());
    let tool_label = format!("tool {}", tool.unwrap_or_default());
    let rules: Vec<Compiled> = policy
        .rules
        .iter()
        .enumerate()
        .map(|(i, r)| compile(r, "global", i))
        .chain(role_scope.into_iter().flat_map(|s| {
            s.rules
                .iter()
                .enumerate()
                .map(|(i, r)| compile(r, &role_label, i))
        }))
        .chain(tool_scope.into_iter().flat_map(|s| {
            s.rules
                .iter()
                .enumerate()
                .map(|(i, r)| compile(r, &tool_label, i))
        }))
        .collect();
    let judged = literal.as_deref().unwrap_or(&host);
    let tool_default = tool_scope.and_then(|s| s.default.as_deref());
    let role_default = role_scope.and_then(|s| s.default.as_deref());
    let fallback = tool_default.or(role_default).unwrap_or(&policy.default);
    let from = if tool_default.is_some() {
        format!("{tool_label} default")
    } else if role_default.is_some() {
        format!("{role_label} default")
    } else {
        "default".into()
    };
    let by_default = decision(fallback == "allow", &host, &format!("{from} ({fallback})"));
    if let Some(deny) = rules
        .iter()
        .find(|c| c.is("deny") && c.matches(judged, target, &addresses))
    {
        return decision(false, &host, &deny.label);
    }
    if name_only {
        let address_rules: Vec<&Compiled> = rules
            .iter()
            .filter(|c| c.is_range() && c.covers(target))
            .collect();
        let name_allow = rules
            .iter()
            .find(|c| c.is("allow") && c.is_name() && c.matches(judged, target, &[]));
        if address_rules.is_empty() {
            return name_allow.map_or(by_default, |a| decision(true, &host, &a.label));
        }
        if name_allow.is_none()
            && fallback == "deny"
            && !address_rules.iter().any(|c| c.is("allow"))
        {
            return by_default;
        }
        return EgressDecision {
            provisional: true,
            ..decision(true, &host, "name not denied; addresses not yet known")
        };
    }
    rules
        .iter()
        .find(|c| c.is("allow") && c.matches(judged, target, &addresses))
        .map_or(by_default, |a| decision(true, &host, &a.label))
}

// ─── The judge ──────────────────────────────────────────────────────────────

/// Resolve a host to the addresses a connection would use (`lookup` with
/// `all: true`); `None` when it does not resolve.
pub type Resolve = dyn Fn(&str) -> Option<Vec<String>> + Send + Sync;

/// The system resolver (blocking, as the git tool's own process runs are).
#[must_use]
pub fn system_resolve(host: &str) -> Option<Vec<String>> {
    let host = host.trim_start_matches('[').trim_end_matches(']');
    match (host, 0).to_socket_addrs() {
        Ok(addrs) => Some(addrs.map(|a| a.ip().to_string()).collect()),
        Err(err) => {
            tracing::debug!(host, %err, "Egress: host does not resolve; judged by name alone");
            None
        }
    }
}

/// The configured policy as an [`EgressJudge`]: `precheckEgressName`, then
/// the host resolved and `enforceEgress` with its addresses, as
/// `enforceGitRemotes` does. Refusals are logged and audited
/// (`reportEgressDenial`).
pub struct PolicyJudge {
    policy: EgressPolicy,
    /// The tool id the calls run as (`EgressSubject.tool`).
    tool: std::borrow::Cow<'static, str>,
    /// `EgressPath` for the audit row: `git`, `github`, `browser`, …
    path: &'static str,
    db: Option<PgPool>,
    resolve: Box<Resolve>,
}

impl PolicyJudge {
    /// The judge for `policy`, or `None` when the policy changes nothing
    /// (Node's "no policy: nothing to do").
    #[must_use]
    pub fn active(
        policy: EgressPolicy,
        tool: impl Into<std::borrow::Cow<'static, str>>,
        path: &'static str,
        db: Option<PgPool>,
    ) -> Option<Self> {
        egress_policy_active(&policy).then(|| Self {
            policy,
            tool: tool.into(),
            path,
            db,
            resolve: Box::new(system_resolve),
        })
    }

    /// The same judge with another resolver (tests stub DNS).
    #[must_use]
    pub fn with_resolver(mut self, resolve: Box<Resolve>) -> Self {
        self.resolve = resolve;
        self
    }

    fn subject(tool: &str, ctx: &ToolContext) -> EgressSubject {
        EgressSubject {
            tool: Some(tool.to_owned()),
            role: Some(ctx.role.clone()).filter(|r| !r.is_empty()),
            roles: ctx.egress_role_chain.clone(),
        }
    }
}

/// The judge the native tool registry attaches to a group, from the
/// install's `security.egressPolicy`: `None` (a plain group) when the policy
/// changes nothing. `tool`/`path`: `git`/`git`, `github`/`github` (its
/// `repo_clone` remotes are audited as `git`), `browser`/`browser`. Build
/// the group with `judge.map_or_else(Git::new, Git::with_egress)`, the same
/// for `Github`, and `Browser::with_egress` when `Some`.
#[must_use]
pub fn judge(
    policy: &EgressPolicy,
    tool: &'static str,
    path: &'static str,
    db: Option<PgPool>,
) -> Option<std::sync::Arc<dyn EgressJudge>> {
    PolicyJudge::active(policy.clone(), tool, path, db)
        .map(|j| std::sync::Arc::new(j) as std::sync::Arc<dyn EgressJudge>)
}

impl EgressJudge for PolicyJudge {
    fn refuses(&self, ctx: &ToolContext, target: &EgressTarget) -> Option<Denial> {
        let named = evaluate_egress(&self.policy, &Self::subject(&self.tool, ctx), target, None);
        if !named.allowed {
            // Refused by name: no lookup needed.
            return self.refuses_resolved(ctx, target, None);
        }
        let addresses = (self.resolve)(&target.host);
        self.refuses_resolved(ctx, target, addresses.as_deref())
    }

    fn refuses_resolved(
        &self,
        ctx: &ToolContext,
        target: &EgressTarget,
        addresses: Option<&[String]>,
    ) -> Option<Denial> {
        let subject = Self::subject(&self.tool, ctx);
        let deny = |d: EgressDecision| {
            Some(Denial {
                host: d.host,
                rule: d.rule,
            })
        };
        let named = evaluate_egress(&self.policy, &subject, target, None);
        if !named.allowed {
            return deny(named);
        }
        let decision = evaluate_egress(&self.policy, &subject, target, addresses);
        if decision.provisional {
            return deny(EgressDecision {
                rule: "its addresses are not known, and an address rule applies".into(),
                ..decision
            });
        }
        (!decision.allowed).then_some(decision).and_then(deny)
    }

    fn refuses_hop(
        &self,
        ctx: &ToolContext,
        target: &EgressTarget,
        resolved: Option<&[String]>,
    ) -> Option<Denial> {
        let subject = Self::subject(&self.tool, ctx);
        let mut decision = evaluate_egress(&self.policy, &subject, target, resolved);
        // A provisional answer passes the precheck only (`precheckEgressName`);
        // with the addresses known it is a refusal (`enforceEgress`).
        if decision.provisional && resolved.is_some() {
            decision.allowed = false;
            decision.rule = "its addresses are not known, and an address rule applies".into();
        }
        (!decision.allowed).then_some(Denial {
            host: decision.host,
            rule: decision.rule,
        })
    }

    fn role(&self, ctx: &ToolContext) -> Option<String> {
        Some(ctx.role.clone()).filter(|r| !r.is_empty())
    }

    fn require_enforcement(&self) -> bool {
        self.policy.require_enforcement
    }

    fn report(
        &self,
        ctx: &ToolContext,
        tool: &str,
        host: &str,
        port: u32,
        scheme: &str,
        rule: &str,
    ) {
        self.report_as(self.path, ctx, tool, host, port, scheme, rule);
    }

    fn report_as(
        &self,
        path: &'static str,
        ctx: &ToolContext,
        tool: &str,
        host: &str,
        port: u32,
        scheme: &str,
        rule: &str,
    ) {
        let Some(db) = self.db.clone() else {
            return;
        };
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            tracing::warn!(
                host,
                port,
                "Egress refusal could not be written to the audit log: no runtime"
            );
            return;
        };
        let details = audit_details(path, ctx, tool, host, port, scheme, rule);
        let user = if ctx.user_id.is_empty() {
            "system".to_owned()
        } else {
            ctx.user_id.clone()
        };
        let session = Some(ctx.session_id.clone()).filter(|s| !s.is_empty());
        let resource = format!("{host}:{port}");
        rt.spawn(async move {
            let written = crate::middleware::audit(
                &db,
                &user,
                "permission_denied",
                "egress",
                &resource,
                session.as_deref(),
                &details,
            )
            .await;
            if let Err(err) = written {
                tracing::warn!(%err, %details, "Egress refusal could not be written to the audit log");
            }
        });
    }
}

/// One hop of a guarded fetch inside a tool call (`precheckEgressUrl` with
/// `resolved` `None`, `enforceEgressForUrl` with the vetted addresses in
/// `fetchGuarded`): `Err` with the refusal message, logged and audited, when
/// the policy refuses the URL's host. Pass it as the
/// [`octipus_models::ssrf::HopCheck`] so every redirect hop is judged too.
///
/// # Errors
/// The `EgressDeniedError` message.
pub fn hop_refusal(
    judge: &dyn crate::git::EgressJudge,
    ctx: &ToolContext,
    tool: &str,
    url: &str,
    resolved: Option<&[std::net::IpAddr]>,
) -> Result<(), String> {
    let Some(target) = crate::browser::egress_target_of(url) else {
        return Ok(());
    };
    let resolved: Option<Vec<String>> =
        resolved.map(|a| a.iter().map(ToString::to_string).collect());
    judge
        .refuses_hop(ctx, &target, resolved.as_deref())
        .map_or(Ok(()), |d| {
            let err = crate::git::egress_denied(
                judge,
                ctx,
                tool,
                &d.host,
                target.port,
                target.scheme,
                &d.rule,
            );
            Err(err.message().to_owned())
        })
}

/// `reportEgressDenial`'s details: host, port, scheme, tool, role, rule and
/// path — never a path of the URL, query, header or body.
fn audit_details(
    path: &str,
    ctx: &ToolContext,
    tool: &str,
    host: &str,
    port: u32,
    scheme: &str,
    rule: &str,
) -> Value {
    let caller_role = Some(&ctx.role).filter(|r| !r.is_empty());
    json!({ "host": host, "port": port, "scheme": scheme, "tool": tool, "role": caller_role, "rule": rule, "path": path })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_judge_only_for_an_active_policy_and_git_remotes_audit_as_git() {
        use std::sync::Mutex;
        // Which EgressPath a git-remote refusal is audited under.
        struct Paths(Mutex<Vec<&'static str>>, PolicyJudge);
        impl EgressJudge for Paths {
            fn refuses(&self, ctx: &ToolContext, t: &EgressTarget) -> Option<Denial> {
                self.1.refuses(ctx, t)
            }
            fn report(&self, _: &ToolContext, _: &str, _: &str, _: u32, _: &str, _: &str) {
                self.0.lock().unwrap().push("github");
            }
            fn report_as(
                &self,
                path: &'static str,
                _: &ToolContext,
                _: &str,
                _: &str,
                _: u32,
                _: &str,
                _: &str,
            ) {
                self.0.lock().unwrap().push(path);
            }
        }
        assert!(judge(&EgressPolicy::default(), "git", "git", None).is_none());
        let policy: EgressPolicy = serde_json::from_value(
            json!({ "rules": [{ "action": "deny", "host": "denied.example" }] }),
        )
        .unwrap();
        let active = judge(&policy, "github", "github", None).unwrap();
        let ctx = ToolContext::default();
        assert!(active.refuses(&ctx, &https("denied.example")).is_some());
        assert!(active.refuses(&ctx, &https("1.1.1.1")).is_none());

        let paths = Paths(
            Mutex::new(Vec::new()),
            PolicyJudge::active(policy, "github", "github", None)
                .unwrap()
                .with_resolver(Box::new(|_| None)),
        );
        let urls = ["https://denied.example/o/r.git".to_owned()];
        assert!(crate::git::enforce_git_remotes(&paths, &ctx, "github", &urls).is_err());
        assert_eq!(*paths.0.lock().unwrap(), ["git"]);
    }

    fn https(host: &str) -> EgressTarget {
        EgressTarget {
            host: host.into(),
            port: 443,
            scheme: "https",
        }
    }

    /// A guarded-fetch hop (image downloads, linked schemas): a refused host
    /// is reported once with the denial message; allowed hosts and URLs that
    /// are not http(s) pass without a report.
    #[test]
    fn hop_refusal_reports_a_refused_host_and_passes_the_rest() {
        use std::sync::Mutex;
        struct Recorder(Mutex<Vec<String>>, PolicyJudge);
        impl EgressJudge for Recorder {
            fn refuses(&self, ctx: &ToolContext, t: &EgressTarget) -> Option<Denial> {
                self.1.refuses(ctx, t)
            }
            fn refuses_hop(
                &self,
                ctx: &ToolContext,
                t: &EgressTarget,
                resolved: Option<&[String]>,
            ) -> Option<Denial> {
                self.1.refuses_hop(ctx, t, resolved)
            }
            fn report(&self, _: &ToolContext, tool: &str, host: &str, port: u32, _: &str, _: &str) {
                self.0.lock().unwrap().push(format!("{tool} {host}:{port}"));
            }
        }
        let policy: EgressPolicy = serde_json::from_value(
            json!({ "rules": [{ "action": "deny", "host": "cdn.denied.example" }] }),
        )
        .unwrap();
        let judge = Recorder(
            Mutex::new(Vec::new()),
            PolicyJudge::active(policy, "imagegen", "fetch", None)
                .unwrap()
                .with_resolver(Box::new(|_| Some(vec!["93.184.216.34".into()]))),
        );
        let ctx = ToolContext::default();
        let err = hop_refusal(
            &judge,
            &ctx,
            "imagegen",
            "https://cdn.denied.example/a.png",
            None,
        )
        .unwrap_err();
        assert!(err.starts_with("Network access to cdn.denied.example:443 (https) is denied by the operator's egress policy for tool imagegen"), "{err}");
        assert_eq!(
            hop_refusal(&judge, &ctx, "imagegen", "https://ok.example/a.png", None),
            Ok(())
        );
        assert_eq!(
            hop_refusal(&judge, &ctx, "imagegen", "data:image/png;base64,AA", None),
            Ok(())
        );
        assert_eq!(
            *judge.0.lock().unwrap(),
            ["imagegen cdn.denied.example:443"]
        );
    }

    /// Review finding (C1bc): a guarded-fetch hop is judged on the vetted
    /// addresses it is pinned to, not on another lookup of the judge's own.
    /// The judge's resolver answers an allowed address; the pinned address is
    /// in a denied range, so the hop is refused. The precheck (no addresses)
    /// lets a provisional name pass, then the pinned answer decides.
    #[test]
    fn hop_refusal_judges_the_pinned_addresses_not_a_second_lookup() {
        let policy: EgressPolicy = serde_json::from_value(json!({
            "default": "deny",
            "rules": [{ "action": "allow", "cidr": "93.184.216.0/24" }],
        }))
        .unwrap();
        let judge = PolicyJudge::active(policy, "imagegen", "fetch", None)
            .unwrap()
            .with_resolver(Box::new(|_| Some(vec!["93.184.216.34".into()])));
        let ctx = ToolContext::default();
        let url = "https://img.rebind.example/a.png";
        let allowed: [std::net::IpAddr; 1] = ["93.184.216.34".parse().unwrap()];
        let other: [std::net::IpAddr; 1] = ["203.0.114.9".parse().unwrap()];
        assert_eq!(hop_refusal(&judge, &ctx, "imagegen", url, None), Ok(()));
        assert_eq!(
            hop_refusal(&judge, &ctx, "imagegen", url, Some(&allowed)),
            Ok(())
        );
        let err = hop_refusal(&judge, &ctx, "imagegen", url, Some(&other)).unwrap_err();
        assert!(err.contains("img.rebind.example:443"), "{err}");
        // The name-only `refuses` path (git, browser) still resolves itself.
        assert!(judge.refuses(&ctx, &https("img.rebind.example")).is_none());
    }

    #[test]
    fn ipv6_ranges_cover_ipv4_as_node_blocklist_does() {
        let any6 = parse_cidr("::/0").unwrap();
        assert!(any6.check("1.2.3.4"));
        assert!(!parse_cidr("2001:db8::/32").unwrap().check("1.2.3.4"));
        let any4 = parse_cidr("0.0.0.0/0").unwrap();
        assert!(!any4.check("::5"));
        assert!(any4.check("::ffff:1.2.3.4"));
        assert_eq!(
            parse_cidr("::ffff:203.0.113.0/120"),
            parse_cidr("203.0.113.0/24")
        );
        assert_eq!(parse_cidr("::ffff:0:0/90"), None);
    }

    #[test]
    fn a_provisional_name_is_refused_when_nothing_resolves() {
        let policy: EgressPolicy = serde_json::from_value(json!({
            "default": "deny",
            "rules": [{ "action": "allow", "host": "good.com" }, { "action": "deny", "cidr": "203.0.113.0/24" }]
        }))
        .unwrap();
        let judge = PolicyJudge::active(policy, "git", "git", None)
            .unwrap()
            .with_resolver(Box::new(|_| None));
        let ctx = ToolContext::default();
        let d = judge.refuses(&ctx, &https("good.com")).unwrap();
        assert_eq!(
            d.rule,
            "its addresses are not known, and an address rule applies"
        );
        let resolving = PolicyJudge::active(judge.policy.clone(), "git", "git", None)
            .unwrap()
            .with_resolver(Box::new(|_| Some(vec!["93.184.216.34".into()])));
        assert_eq!(resolving.refuses(&ctx, &https("good.com")), None);
        assert!(PolicyJudge::active(EgressPolicy::default(), "git", "git", None).is_none());
    }
}
