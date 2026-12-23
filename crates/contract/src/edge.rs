// SPDX-License-Identifier: FSL-1.1-ALv2
//! The traffic rules of `spec.edge`: maintenance mode, redirects and extra response headers.
//!
//! Caddy replaces `{...}` placeholders (environment variables, files) in header values, redirect
//! targets and path matchers, so none of these may contain a brace.

use serde::{Deserialize, Serialize};
use std::net::IpAddr;

pub const MAX_REDIRECTS: usize = 50;
pub const MAX_HEADERS: usize = 20;
pub const MAX_ALLOW: usize = 20;
pub const MAX_MESSAGE_CHARS: usize = 300;

/// The edge answers every visitor with a maintenance page (503); the container keeps running.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Maintenance {
    /// Plain text shown on the page.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub message: String,
    /// IP addresses or CIDR ranges that still reach the application.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub allow: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Redirect {
    /// A path (`/old`) or a prefix (`/old/*`).
    pub from: String,
    /// A path or an `https://` URL, used as it is. Ending in `/*` (only with a `from` that does
    /// too), the rest of the requested path is put in its place.
    pub to: String,
    pub status: u16,
}

impl Redirect {
    /// What the rest of the path is appended to, ending in `/`; `None` when `to` is used as it is.
    pub fn carried_base(&self) -> Option<&str> {
        (self.from.ends_with("/*") && self.to.ends_with("/*"))
            .then(|| &self.to[..self.to.len() - 1])
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResponseHeader {
    pub name: String,
    pub value: String,
}

fn valid_range(text: &str) -> bool {
    let (address, prefix) = match text.split_once('/') {
        Some((address, prefix)) => (address, Some(prefix)),
        None => (text, None),
    };
    let Ok(address) = address.parse::<IpAddr>() else { return false };
    let max = if address.is_ipv4() { 32 } else { 128 };
    // `/0` would let everybody through, which is maintenance mode switched off.
    prefix.is_none_or(|p| p.parse::<u8>().is_ok_and(|p| (1..=max).contains(&p)))
}

impl Maintenance {
    pub fn validate(&self) -> Result<(), String> {
        if self.message.chars().count() > MAX_MESSAGE_CHARS
            || self.message.chars().any(|c| c.is_control() && c != '\n' && c != '\r')
        {
            return Err(format!(
                "edge.maintenance.message: plain text of at most {MAX_MESSAGE_CHARS} characters"
            ));
        }
        if self.allow.len() > MAX_ALLOW {
            return Err(format!("edge.maintenance.allow has at most {MAX_ALLOW} entries"));
        }
        match self.allow.iter().find(|range| !valid_range(range)) {
            Some(bad) => Err(format!("edge.maintenance.allow: {bad:?} is not an IP or CIDR range")),
            None => Ok(()),
        }
    }
}

fn valid_from(from: &str) -> bool {
    let path = from.strip_suffix("/*").map_or(from, |p| if p.is_empty() { "/" } else { p });
    path.starts_with('/')
        && !path.starts_with("//")
        && from.len() <= 200
        && path.chars().all(|c| c.is_alphanumeric() || "/-_.~!$&'()+,;=:@".contains(c))
}

/// Visible ASCII without the characters Caddy or a browser would read as something else.
fn plain_url(text: &str) -> bool {
    text.bytes().all(|b| b.is_ascii_graphic() && !b"{}\\\"<>".contains(&b))
}

fn valid_to(to: &str) -> bool {
    if to.len() > 500 || !plain_url(to) {
        return false;
    }
    match to.strip_prefix("https://") {
        Some(rest) => {
            let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
            let (host, port) = authority.split_once(':').unwrap_or((authority, "443"));
            crate::model::valid_host(host) && !host.starts_with('*') && port.parse::<u16>().is_ok()
        }
        None => to.starts_with('/') && !to.starts_with("//"),
    }
}

/// The path `to` leads to on this same application, if it does.
fn local_path<'a>(to: &'a str, own_hosts: &[String]) -> Option<&'a str> {
    let path = match to.strip_prefix("https://") {
        Some(rest) => {
            let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
            let host = rest[..end].split(':').next().unwrap_or("");
            if !own_hosts.iter().any(|own| own.eq_ignore_ascii_case(host)) {
                return None;
            }
            &rest[end..]
        }
        None => to,
    };
    let path = path.split(['?', '#']).next().unwrap_or("");
    Some(if path.is_empty() { "/" } else { path })
}

fn matches(from: &str, path: &str) -> bool {
    let (from, path) = (from.to_lowercase(), path.to_lowercase());
    match from.strip_suffix('*') {
        Some(prefix) => path.starts_with(prefix),
        None => path == from,
    }
}

/// Longer than any address a redirect should grow to.
const MAX_WALKED_BYTES: usize = 2000;

/// The `from` of a rule in a chain that never ends (the first matching rule wins, as at the edge).
/// Walks the rules from every `from`, with `~` standing for the rest of a prefix.
pub fn redirect_loop<'a>(rules: &'a [Redirect], own_hosts: &[String]) -> Option<&'a str> {
    let first = |path: &str| rules.iter().position(|r| matches(&r.from, path));
    rules.iter().find_map(|start| {
        let mut path = start.from.to_lowercase().replace('*', "~");
        let mut seen = std::collections::HashSet::new();
        loop {
            let at = first(&path)?;
            // Every step of a chain that ends uses another rule or shortens the path by a
            // segment; a `from` has at most 100 of them.
            if !seen.insert(path.clone())
                || seen.len() > rules.len() + 100
                || path.len() > MAX_WALKED_BYTES
            {
                return Some(rules[at].from.as_str());
            }
            let rule = &rules[at];
            let to = rule.to.to_lowercase();
            let next = local_path(&to, own_hosts)?;
            path = match rule.carried_base() {
                Some(_) => {
                    // `rule.from` ends in `/*`; the path matched it.
                    let rest = &path[rule.from.to_lowercase().len() - 1..];
                    let base = &next[..next.len() - 1];
                    format!("{base}{}", rest.trim_start_matches(['/', '\\']))
                }
                None => next.to_owned(),
            };
        }
    })
}

pub fn validate_redirects(rules: &[Redirect]) -> Result<(), String> {
    if rules.len() > MAX_REDIRECTS {
        return Err(format!("edge.redirects has at most {MAX_REDIRECTS} entries"));
    }
    for (index, rule) in rules.iter().enumerate() {
        if !valid_from(&rule.from) {
            return Err(format!("edge.redirects: {:?} is not a path or a prefix/*", rule.from));
        }
        if !valid_to(&rule.to) {
            return Err(format!("edge.redirects: {:?} is not a path or an https URL", rule.to));
        }
        if rule.to.ends_with("/*") && (!rule.from.ends_with("/*") || rule.to.contains(['?', '#'])) {
            return Err(format!(
                "edge.redirects: {:?} may end in /* only when from does, without ? or #",
                rule.to
            ));
        }
        if ![301, 302, 307, 308].contains(&rule.status) {
            return Err("edge.redirects: status must be 301, 302, 307 or 308".into());
        }
        if rules[..index].iter().any(|r| r.from.eq_ignore_ascii_case(&rule.from)) {
            return Err(format!("edge.redirects: {:?} is there twice", rule.from));
        }
    }
    match redirect_loop(rules, &[]) {
        Some(from) => Err(format!("edge.redirects: {from:?} redirects back to itself")),
        None => Ok(()),
    }
}

/// Headers of the connection, of the edge's own features, or that would let a response set
/// cookies or lie about its body.
const DENIED: [&str; 18] = [
    "alt-svc",
    "connection",
    "content-encoding",
    "content-length",
    "content-type",
    "date",
    "host",
    "keep-alive",
    "location",
    "retry-after",
    "server",
    "set-cookie",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
    "via",
    "www-authenticate",
];

fn header_allowed(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    !name.is_empty()
        && name.len() <= 64
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        && !DENIED.contains(&name.as_str())
        && name != "x-robots-tag"
        && !["proxy-", "sec-websocket-", "x-engine-"].iter().any(|p| name.starts_with(p))
}

pub fn validate_headers(headers: &[ResponseHeader]) -> Result<(), String> {
    if headers.len() > MAX_HEADERS {
        return Err(format!("edge.headers has at most {MAX_HEADERS} entries"));
    }
    for (index, header) in headers.iter().enumerate() {
        if !header_allowed(&header.name) {
            return Err(format!("edge.headers: {:?} may not be set", header.name));
        }
        let value = &header.value;
        if value.is_empty()
            || value.len() > 1024
            || !value.bytes().all(|b| (b' '..=b'~').contains(&b) && b != b'{' && b != b'}')
        {
            return Err(format!(
                "edge.headers: the value of {} must be 1 to 1024 printable ASCII characters \
                 without braces",
                header.name
            ));
        }
        if headers[..index].iter().any(|h| h.name.eq_ignore_ascii_case(&header.name)) {
            return Err(format!("edge.headers: {} is there twice", header.name));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(from: &str, to: &str) -> Redirect {
        Redirect { from: from.into(), to: to.into(), status: 301 }
    }

    #[test]
    fn loops_are_found_through_prefixes_and_own_hosts() {
        let own = ["a.example.com".to_owned()];
        assert_eq!(redirect_loop(&[rule("/a", "/b"), rule("/b", "/c")], &own), None);
        assert_eq!(redirect_loop(&[rule("/a", "/b"), rule("/b", "/A?x=1")], &own), Some("/a"));
        assert_eq!(redirect_loop(&[rule("/x/*", "/x/new")], &own), Some("/x/*"));
        assert_eq!(redirect_loop(&[rule("/*", "/new")], &own), Some("/*"));
        assert_eq!(redirect_loop(&[rule("/x/*", "/x")], &own), None);
        let away = [rule("/*", "https://b.example.com/")];
        assert_eq!(redirect_loop(&away, &own), None);
        let back = [rule("/a", "https://A.example.com/a")];
        assert_eq!(redirect_loop(&back, &own), Some("/a"));
        // A rule that only leads into a loop is not the looping one.
        let into = [rule("/in", "/a"), rule("/a", "/a")];
        assert_eq!(redirect_loop(&into, &own), Some("/a"));
    }

    #[test]
    fn loops_are_found_when_the_rest_of_the_path_is_carried() {
        let own = ["a.example.com".to_owned()];
        let looping = |rules: &[Redirect]| redirect_loop(rules, &own).is_some();
        assert!(looping(&[rule("/a/*", "/a/b/*")]));
        assert!(looping(&[rule("/a/*", "/a/*")]));
        assert!(looping(&[rule("/*", "/yeni/*")]));
        assert!(looping(&[rule("/a/*", "https://a.example.com/a/x/*")]));
        assert!(looping(&[rule("/a/*", "/b/*"), rule("/b/c/*", "/a/c/*")]));
        assert!(looping(&[rule("/a/*", "/b/*"), rule("/b/x", "/a/x")]));
        // Each step drops a segment, so it ends.
        assert!(!looping(&[rule("/a/b/*", "/a/*")]));
        assert!(!looping(&[rule("/eski/*", "/yeni/*"), rule("/yeni", "/")]));
        assert!(!looping(&[rule("/eski/*", "/*")]));
        assert!(!looping(&[rule("/a/*", "https://b.example.com/a/*")]));
    }

    #[test]
    fn redirect_rules_are_checked() {
        for good in [rule("/eski/*", "/*"), rule("/eski/*", "https://b.example.com/*")] {
            assert_eq!(validate_redirects(&[good]), Ok(()));
        }
        for bad in [
            rule("/a", "/b/*"),
            rule("/a/*", "//*"),
            rule("/a/*", "https://*"),
            rule("/a/*", "https://b.example.com/?u=/*"),
        ] {
            assert!(validate_redirects(std::slice::from_ref(&bad)).is_err(), "{bad:?}");
        }
        for good in [rule("/eski", "/yeni"), rule("/hakkımızda/*", "https://b.example.com/x?y=1")]
        {
            assert_eq!(validate_redirects(&[good]), Ok(()));
        }
        for bad in [
            rule("eski", "/y"),
            rule("//x", "/y"),
            rule("/a*b", "/y"),
            rule("/{env.HOME}", "/y"),
            rule("/a", "//evil.example.com"),
            rule("/a", "http://b.example.com/"),
            rule("/a", "https://u@b.example.com/"),
            rule("/a", "/{env.HOME}"),
            rule("/a", "/b\r\nX: y"),
            Redirect { status: 200, ..rule("/a", "/b") },
        ] {
            assert!(validate_redirects(std::slice::from_ref(&bad)).is_err(), "{bad:?}");
        }
        assert!(validate_redirects(&[rule("/a", "/b"), rule("/A", "/c")]).is_err());
    }

    #[test]
    fn dangerous_headers_and_values_are_denied() {
        let one = |name: &str, value: &str| {
            validate_headers(&[ResponseHeader { name: name.into(), value: value.into() }])
        };
        assert_eq!(one("Content-Security-Policy", "default-src 'self'"), Ok(()));
        for name in [
            "Set-Cookie",
            "server",
            "Connection",
            "Transfer-Encoding",
            "X-Robots-Tag",
            "Location",
            "Proxy-Foo",
            "X-Engine-Sig",
            "a b",
            "",
        ] {
            assert!(one(name, "x").is_err(), "{name}");
        }
        for value in ["a\r\nSet-Cookie: x", "a\nb", "{env.HOME}", "", "ğ"] {
            assert!(one("X-A", value).is_err(), "{value:?}");
        }
    }

    #[test]
    fn the_allow_list_takes_addresses_and_ranges_only() {
        let allow = |range: &str| {
            Maintenance { allow: vec![range.into()], ..Default::default() }.validate()
        };
        for good in ["203.0.113.7", "203.0.113.0/24", "2001:db8::/32"] {
            assert_eq!(allow(good), Ok(()), "{good}");
        }
        for bad in ["0.0.0.0/0", "example.com", "1.2.3.4/33", "{env.X}"] {
            assert!(allow(bad).is_err(), "{bad}");
        }
    }
}
