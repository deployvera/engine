// SPDX-License-Identifier: FSL-1.1-ALv2
//! The Caddy handlers of a workload's traffic rules (`contract::edge`) and the pages the edge
//! answers with itself. Caddy replaces `{...}` in bodies, headers and `Location`: what comes from
//! the spec is validated without braces, and the maintenance message has its braces encoded.

use contract::edge::Maintenance;
use contract::model::Edge;
use serde_json::{Map, Value, json};

/// Extra response headers, set when the response is written so they win over the application's.
pub fn headers(edge: &Edge) -> Option<Value> {
    let set: Map<String, Value> =
        edge.headers.iter().map(|h| (h.name.clone(), json!([h.value]))).collect();
    (!set.is_empty())
        .then(|| json!({ "handler": "headers", "response": { "deferred": true, "set": set } }))
}

/// Captures what follows the prefix, from the request as it was sent (still percent-encoded).
/// Segments are skipped by number so that the encoding of the prefix does not matter, and every
/// leading slash or backslash, encoded or not, is left out: after a base ending in `/` the result
/// can never start with `//` and lead to another site. The pattern matches any request.
fn rest_pattern(from: &str) -> String {
    let segments = from.split('/').filter(|s| !s.is_empty() && *s != "*").count();
    format!("^(?:/+[^/?]+){{0,{segments}}}(?:/|\\\\|%2[Ff]|%5[Cc])*([^?]*)")
}

/// The first matching rule wins; a request that matches none goes on to the application.
pub fn redirects(edge: &Edge) -> Option<Value> {
    let routes: Vec<Value> = edge
        .redirects
        .iter()
        .enumerate()
        .map(|(index, rule)| {
            let mut matcher = json!({ "path": [rule.from] });
            let mut to = rule.to.clone();
            if let Some(base) = rule.carried_base() {
                let name = format!("rest{index}");
                to = format!("{base}{{http.regexp.{name}.1}}");
                matcher["vars_regexp"] = json!({ "{http.request.uri}": {
                    "name": name,
                    "pattern": rest_pattern(&rule.from)
                } });
            }
            let query =
                if rule.to.contains(['?', '#']) { "" } else { "{http.request.uri.prefixed_query}" };
            json!({
                "match": [matcher],
                "handle": [{
                    "handler": "static_response",
                    "status_code": rule.status,
                    "headers": { "Location": [format!("{to}{query}")] }
                }],
                "terminal": true
            })
        })
        .collect();
    (!routes.is_empty()).then(|| json!({ "handler": "subroute", "routes": routes }))
}

fn escape_html(text: &str) -> String {
    text.chars()
        .map(|c| match c {
            '&' => "&amp;".to_owned(),
            '<' => "&lt;".to_owned(),
            '>' => "&gt;".to_owned(),
            '"' => "&quot;".to_owned(),
            '{' => "&#123;".to_owned(),
            '}' => "&#125;".to_owned(),
            '\\' => "&#92;".to_owned(),
            other => other.to_string(),
        })
        .collect()
}

/// A calm page without scripts or outside resources. `{` and `}` are kept out of the style, which
/// is why it sits in attributes.
fn page(title: &str, lines: &str) -> String {
    format!(
        "<!doctype html><html lang=tr><meta charset=utf-8>\
         <meta name=viewport content=\"width=device-width,initial-scale=1\">\
         <meta name=robots content=noindex><title>{title}</title>\
         <body style=\"font:16px/1.6 system-ui,sans-serif;display:grid;place-items:center;\
         min-height:100vh;margin:0;padding:0 20px;text-align:center\">\
         <main><h1 style=\"font-size:22px\">{title}</h1>{lines}</main></body></html>"
    )
}

/// HTML for a browser, one plain line for anything else (an API client, `curl`, a webhook).
fn answer(matcher: Value, status: Value, retry: &str, html: String, plain: &str) -> [Value; 2] {
    let respond = |matcher: Value, kind: &str, body: &str| {
        let mut route = json!({
            "handle": [{
                "handler": "static_response",
                "status_code": status,
                "headers": {
                    "Content-Type": [kind],
                    "Retry-After": [retry],
                    "Cache-Control": ["no-store"]
                },
                "body": body
            }],
            "terminal": true
        });
        if matcher != json!({}) {
            route["match"] = json!([matcher]);
        }
        route
    };
    let mut browser = matcher.clone();
    browser["header"] = json!({ "Accept": ["*text/html*"] });
    [
        respond(browser, "text/html; charset=utf-8", &html),
        respond(matcher, "text/plain; charset=utf-8", plain),
    ]
}

pub fn maintenance(maintenance: &Maintenance) -> Value {
    let message = maintenance.message.trim().replace('\r', "");
    let mut lines = String::from(
        "<p>Kısa bir bakım yapıyoruz. Biraz sonra tekrar deneyin.</p>\
         <p lang=en style=\"opacity:.6\">Under maintenance. Please try again soon.</p>",
    );
    if !message.is_empty() {
        lines = format!("<p style=\"white-space:pre-line\">{}</p>{lines}", escape_html(&message));
    }
    // Everybody, or everybody but the allowed addresses (`client_ip` is the visitor, also behind
    // a trusted front proxy).
    let matcher = if maintenance.allow.is_empty() {
        json!({})
    } else {
        json!({ "not": [{ "client_ip": { "ranges": maintenance.allow } }] })
    };
    let routes =
        answer(matcher, json!(503), "300", page("Bakım çalışması", &lines), "Under maintenance.\n");
    json!({ "handler": "subroute", "routes": routes })
}

/// What a visitor sees when the application does not answer (no upstream, refused, timed out),
/// instead of an empty response. Nothing about the server is in it.
pub fn error_pages() -> Value {
    let matcher = json!({ "vars": { "{http.error.status_code}": ["502", "503", "504"] } });
    let routes = answer(
        matcher,
        json!("{http.error.status_code}"),
        "30",
        page(
            "Site şu anda yanıt vermiyor",
            "<p>Birkaç dakika sonra sayfayı yenileyin.</p>\
             <p lang=en style=\"opacity:.6\">This site is temporarily unavailable.</p>",
        ),
        "This site is temporarily unavailable.\n",
    );
    json!({ "routes": routes })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::caddy::{Options, Route, enable_access_log, render};
    use contract::edge::{Redirect, ResponseHeader};

    fn route_of(edge: Edge) -> Value {
        let mut route = Route::new("a.example.com", &["10.0.0.1:80"]);
        route.edge = edge;
        let (document, skipped) = render(&[route], &Options::default());
        assert!(skipped.is_empty());
        document["apps"]["http"]["servers"]["engine"]["routes"][0]["handle"].clone()
    }

    fn kinds(handle: &Value) -> Vec<&str> {
        handle.as_array().unwrap().iter().map(|h| h["handler"].as_str().unwrap()).collect()
    }

    #[test]
    fn a_prefix_to_a_prefix_carries_the_rest_from_the_raw_uri() {
        let rule = |from: &str, to: &str| contract::edge::Redirect {
            from: from.into(),
            to: to.into(),
            status: 302,
        };
        let edge = Edge {
            redirects: vec![rule("/eski/x/*", "/*"), rule("/eski/*", "/yeni")],
            ..Edge::default()
        };
        let routes = redirects(&edge).unwrap()["routes"].clone();
        let carried = &routes[0]["match"][0]["vars_regexp"]["{http.request.uri}"];
        assert_eq!(carried["pattern"], r"^(?:/+[^/?]+){0,2}(?:/|\\|%2[Ff]|%5[Cc])*([^?]*)");
        assert_eq!(
            routes[0]["handle"][0]["headers"]["Location"][0],
            "/{http.regexp.rest0.1}{http.request.uri.prefixed_query}"
        );
        assert!(routes[1]["match"][0].get("vars_regexp").is_none());
    }

    #[test]
    fn a_workload_without_rules_is_only_proxied() {
        assert_eq!(kinds(&route_of(Edge::default())), ["reverse_proxy"]);
    }

    #[test]
    fn rules_are_rendered_in_order_before_the_proxy() {
        let edge = Edge {
            noindex: true,
            maintenance: Some(Maintenance {
                message: "{env.HOME} <script>\r\nyarın".into(),
                allow: vec!["203.0.113.0/24".into()],
            }),
            redirects: vec![
                Redirect { from: "/eski/*".into(), to: "/yeni".into(), status: 301 },
                Redirect {
                    from: "/x".into(),
                    to: "https://b.example.com/?q=1".into(),
                    status: 307,
                },
            ],
            headers: vec![ResponseHeader { name: "X-Frame-Options".into(), value: "DENY".into() }],
            ..Edge::default()
        };
        let handle = route_of(edge);
        assert_eq!(kinds(&handle), ["headers", "headers", "subroute", "subroute", "reverse_proxy"]);
        assert_eq!(
            handle[1]["response"],
            json!({ "deferred": true, "set": { "X-Frame-Options": ["DENY"] } })
        );
        let closed = &handle[2]["routes"];
        assert_eq!(closed[0]["match"][0]["header"], json!({ "Accept": ["*text/html*"] }));
        let not = json!([{ "client_ip": { "ranges": ["203.0.113.0/24"] } }]);
        assert_eq!(closed[1]["match"][0]["not"], not);
        let shown = &closed[0]["handle"][0];
        assert_eq!(shown["status_code"], 503);
        assert_eq!(shown["headers"]["Retry-After"], json!(["300"]));
        let body = shown["body"].as_str().unwrap();
        assert!(!body.contains(['{', '}']) && !body.contains("<script>"), "{body}");
        assert!(body.contains("&#123;env.HOME&#125; &lt;script&gt;\nyarın"));
        assert!(closed[1]["handle"][0]["body"] == "Under maintenance.\n");
        let moved = &handle[3]["routes"];
        assert_eq!(moved[0]["match"], json!([{ "path": ["/eski/*"] }]));
        assert_eq!(
            moved[0]["handle"][0]["headers"]["Location"],
            json!(["/yeni{http.request.uri.prefixed_query}"])
        );
        assert_eq!(
            moved[1]["handle"][0]["headers"]["Location"],
            json!(["https://b.example.com/?q=1"])
        );
    }

    #[test]
    fn maintenance_without_an_allow_list_matches_everybody() {
        let routes = maintenance(&Maintenance::default())["routes"].clone();
        assert!(routes[1].get("match").is_none());
        assert!(routes[0]["match"][0].get("not").is_none());
    }

    #[test]
    fn upstream_errors_get_a_page_and_the_access_log_drops_what_identifies_a_visitor() {
        let (mut document, _) = render(&[], &Options::default());
        let errors = &document["apps"]["http"]["servers"]["engine"]["errors"]["routes"];
        assert_eq!(
            errors[0]["match"][0]["vars"]["{http.error.status_code}"],
            json!(["502", "503", "504"])
        );
        assert_eq!(errors[1]["handle"][0]["status_code"], "{http.error.status_code}");
        enable_access_log(&mut document, "127.0.0.1:9125".parse().unwrap());
        let logs = &document["logging"]["logs"];
        assert_eq!(logs["default"]["exclude"], json!(["http.log.access.traffic"]));
        assert_eq!(logs["traffic"]["writer"]["address"], "udp/127.0.0.1:9125");
        let fields = logs["traffic"]["encoder"]["fields"].as_object().unwrap();
        for gone in ["request>remote_ip", "request>client_ip", "request>headers"] {
            assert_eq!(fields[gone]["filter"], "delete", "{gone}");
        }
    }
}
