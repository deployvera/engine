// SPDX-License-Identifier: AGPL-3.0-only
//! Translates the routing table into Caddy's JSON configuration and loads it.

use contract::model::Edge;
use serde_json::{Value, json};
use std::cmp::Ordering;

/// One domain name and the upstreams ("address:port") that serve it, with the edge options of the
/// workload that owns it (`spec.edge`; the default for a hand-written route).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Route {
    pub host: String,
    pub upstreams: Vec<String>,
    pub edge: Edge,
}

impl Route {
    pub fn new(host: &str, upstreams: &[&str]) -> Self {
        Self {
            host: host.to_owned(),
            upstreams: upstreams.iter().map(|upstream| (*upstream).to_owned()).collect(),
            edge: Edge::default(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Options {
    /// Caddy listen addresses, e.g. `[":80", ":443"]`.
    pub listen: Vec<String>,
    /// Let Caddy obtain and renew certificates for the route hosts.
    pub automatic_https: bool,
    /// Issue certificates on demand, at the first TLS handshake for a name, after Caddy has asked
    /// this URL "may I?" (see [`crate::ask`]). Needs `automatic_https`. Nothing is issued at
    /// load time, so a restart never causes a burst of certificate requests.
    pub on_demand_ask: Option<String>,
    /// Sign with Caddy's own local CA instead of ACME (tests and private networks only).
    pub internal_ca: bool,
}

fn upstream_is_valid(upstream: &str) -> bool {
    let Some((address, port)) = upstream.rsplit_once(':') else { return false };
    !address.is_empty()
        && !address.contains(|c: char| c.is_whitespace() || c == '/')
        && port.parse::<u16>().is_ok_and(|port| port != 0)
}

pub fn is_valid(route: &Route) -> bool {
    contract::model::valid_host(&route.host)
        && !route.upstreams.is_empty()
        && route.upstreams.iter().all(|upstream| upstream_is_valid(upstream))
        && route.edge.validate().is_ok()
}

/// Caddy takes the first route that matches, so an exact host must come before any wildcard that
/// also covers it. Exact hosts first (by name), then wildcards, the longest parent first.
fn match_order(a: &str, b: &str) -> Ordering {
    match (a.strip_prefix("*."), b.strip_prefix("*.")) {
        (None, None) => a.cmp(b),
        (None, Some(_)) => Ordering::Less,
        (Some(_), None) => Ordering::Greater,
        (Some(a), Some(b)) => b.len().cmp(&a.len()).then_with(|| a.cmp(b)),
    }
}

/// Builds the Caddy configuration. Returns it with the hosts of the routes that were skipped
/// because they are invalid or duplicated. Output is deterministic (see [`match_order`]).
pub fn render(routes: &[Route], options: &Options) -> (Value, Vec<String>) {
    let mut skipped = Vec::new();
    let mut valid: Vec<&Route> = Vec::new();
    for route in routes {
        if is_valid(route) && !valid.iter().any(|kept| kept.host == route.host) {
            valid.push(route);
        } else {
            skipped.push(route.host.clone());
        }
    }
    valid.sort_by(|a, b| match_order(&a.host, &b.host));

    let routes: Vec<Value> = valid
        .iter()
        .map(|route| {
            let upstreams: Vec<Value> =
                route.upstreams.iter().map(|dial| json!({ "dial": dial })).collect();
            // Headers first, so that the 401 of the authentication carries them too.
            let mut handle: Vec<Value> = Vec::new();
            if route.edge.hides(&route.host) {
                handle.push(json!({
                    "handler": "headers",
                    "response": { "set": { "X-Robots-Tag": ["noindex, nofollow"] } }
                }));
            }
            if let Some(auth) = &route.edge.basic_auth {
                handle.push(json!({
                    "handler": "authentication",
                    "providers": { "http_basic": {
                        "accounts": [{ "username": auth.username, "password": auth.password_hash }],
                        "hash": { "algorithm": "bcrypt" },
                        "realm": "restricted"
                    }}
                }));
            }
            handle.push(json!({
                    "handler": "reverse_proxy",
                    "upstreams": upstreams,
                    "load_balancing": {
                        "selection_policy": { "policy": "round_robin" },
                        "try_duration": "3s"
                    },
                    "health_checks": { "passive": { "fail_duration": "30s", "max_fails": 3 } },
                    // Caddy keeps an idle upstream connection for 2 minutes by default, and the
                    // controller reads every established connection as "somebody is connected".
                    "transport": { "protocol": "http", "keep_alive": { "idle_timeout": "30s" } }
            }));
            json!({
                "match": [{ "host": [route.host] }],
                "handle": handle,
                "terminal": true
            })
        })
        .collect();

    let on_demand = options.automatic_https.then_some(options.on_demand_ask.as_ref()).flatten();
    let mut document = json!({
        "apps": { "http": { "servers": { "engine": {
            "listen": options.listen,
            "routes": routes,
            "automatic_https": {
                "disable": !options.automatic_https,
                "disable_certificates": on_demand.is_some()
            }
        }}}}
    });
    if let Some(endpoint) = on_demand {
        let mut policy = json!({ "on_demand": true });
        if options.internal_ca {
            policy["issuers"] = json!([{ "module": "internal" }]);
        }
        document["apps"]["tls"] = json!({ "automation": {
            "policies": [policy],
            "on_demand": { "permission": { "module": "http", "endpoint": endpoint } }
        }});
    }
    (document, skipped)
}

/// Turns on Caddy's per-host request counters (served by the admin API at `/metrics`). Only used
/// with scale to zero; hosts without a route of their own are counted under one `_other` label.
pub fn enable_host_metrics(document: &mut Value) {
    document["apps"]["http"]["metrics"] = json!({ "per_host": true });
}

/// Loads a configuration through Caddy's admin API (`POST /load`).
pub async fn apply(
    http: &reqwest::Client,
    admin_url: &str,
    document: &Value,
) -> Result<(), String> {
    let url = format!("{}/load", admin_url.trim_end_matches('/'));
    let response = http.post(url).json(document).send().await.map_err(|e| e.to_string())?;
    if response.status().is_success() {
        return Ok(());
    }
    let status = response.status();
    let body = response.text().await.unwrap_or_default();
    Err(format!("caddy rejected the configuration ({status}): {body}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn route(host: &str, upstreams: &[&str]) -> Route {
        Route::new(host, upstreams)
    }

    fn options() -> Options {
        Options {
            listen: vec![":8080".into()],
            automatic_https: false,
            on_demand_ask: None,
            internal_ca: false,
        }
    }

    #[test]
    fn renders_sorted_reverse_proxy_routes() {
        let routes = [
            route("b.example.com", &["10.0.0.2:3000"]),
            route("a.example.com", &["10.0.0.1:80", "10.0.0.3:80"]),
        ];
        let (document, skipped) = render(&routes, &options());
        assert!(skipped.is_empty());

        let server = &document["apps"]["http"]["servers"]["engine"];
        assert_eq!(server["listen"], json!([":8080"]));
        assert_eq!(
            server["automatic_https"],
            json!({ "disable": true, "disable_certificates": false })
        );
        let rendered = server["routes"].as_array().unwrap();
        assert_eq!(rendered[0]["match"][0]["host"], json!(["a.example.com"]));
        assert_eq!(
            rendered[0]["handle"][0]["upstreams"],
            json!([{ "dial": "10.0.0.1:80" }, { "dial": "10.0.0.3:80" }])
        );
        assert_eq!(rendered[1]["match"][0]["host"], json!(["b.example.com"]));
        assert_eq!(
            rendered[0]["handle"][0]["transport"],
            json!({ "protocol": "http", "keep_alive": { "idle_timeout": "30s" } })
        );
    }

    #[test]
    fn rendering_is_independent_of_input_order() {
        let a = route("a.example.com", &["10.0.0.1:80"]);
        let b = route("b.example.com", &["10.0.0.2:80"]);
        let first = render(&[a.clone(), b.clone()], &options()).0;
        let second = render(&[b, a], &options()).0;
        assert_eq!(first, second);
    }

    #[test]
    fn exact_hosts_come_before_wildcards_whatever_the_input_order() {
        let routes = [
            route("*.apps.example.com", &["10.0.0.1:80"]),
            route("*.b.apps.example.com", &["10.0.0.2:80"]),
            route("shop.apps.example.com", &["10.0.0.3:80"]),
            route("*.example.com", &["10.0.0.4:80"]),
            route("a.example.com", &["10.0.0.5:80"]),
        ];
        let hosts = |routes: &[Route]| -> Vec<String> {
            let (document, _) = render(routes, &options());
            let rendered = document["apps"]["http"]["servers"]["engine"]["routes"].clone();
            rendered
                .as_array()
                .unwrap()
                .iter()
                .map(|route| route["match"][0]["host"][0].as_str().unwrap().to_owned())
                .collect()
        };
        let expected = [
            "a.example.com",
            "shop.apps.example.com",
            "*.b.apps.example.com",
            "*.apps.example.com",
            "*.example.com",
        ];
        assert_eq!(hosts(&routes), expected);
        let mut reversed = routes.to_vec();
        reversed.reverse();
        assert_eq!(hosts(&reversed), expected);
    }

    #[test]
    fn skips_invalid_and_duplicate_routes() {
        let routes = [
            route("ok.example.com", &["10.0.0.1:80"]),
            route("ok.example.com", &["10.0.0.9:80"]),
            route("bad host", &["10.0.0.1:80"]),
            route("noport.example.com", &["10.0.0.1"]),
            route("zero.example.com", &["10.0.0.1:0"]),
            route("empty.example.com", &[]),
            route("slash.example.com", &["10.0.0.1/x:80"]),
        ];
        let (document, skipped) = render(&routes, &options());
        let rendered = document["apps"]["http"]["servers"]["engine"]["routes"].as_array().unwrap();
        assert_eq!(rendered.len(), 1);
        assert_eq!(rendered[0]["handle"][0]["upstreams"], json!([{ "dial": "10.0.0.1:80" }]));
        assert_eq!(skipped.len(), 6);
    }

    #[test]
    fn accepts_wildcards_and_ipv6_upstreams() {
        assert!(is_valid(&route("*.apps.example.com", &["[fd00::1]:8080"])));
        assert!(!is_valid(&route("*.", &["10.0.0.1:80"])));
        assert!(!is_valid(&route("-x.example.com", &["10.0.0.1:80"])));
        assert!(!is_valid(&route("*.com", &["10.0.0.1:80"])), "a wildcard over a whole TLD");
        assert!(!is_valid(&route("*.co.uk", &["10.0.0.1:80"])), "a wildcard over a public suffix");
        assert!(!is_valid(&route("*.github.io", &["10.0.0.1:80"])));
        assert!(is_valid(&route("*.example.co.uk", &["10.0.0.1:80"])));
        assert!(is_valid(&route("localhost", &["10.0.0.1:80"])));
    }

    #[test]
    fn automatic_https_follows_the_option() {
        let on = Options {
            listen: vec![":80".into(), ":443".into()],
            automatic_https: true,
            ..options()
        };
        let (document, _) = render(&[], &on);
        assert_eq!(
            document["apps"]["http"]["servers"]["engine"]["automatic_https"],
            json!({ "disable": false, "disable_certificates": false })
        );
        assert!(document["apps"].get("tls").is_none());
    }

    #[test]
    fn on_demand_certificates_ask_the_endpoint_and_skip_load_time_issuing() {
        let ask = Options {
            automatic_https: true,
            on_demand_ask: Some("http://127.0.0.1:9123/ask".into()),
            ..options()
        };
        let (document, _) = render(&[], &ask);
        let server = &document["apps"]["http"]["servers"]["engine"];
        assert_eq!(server["automatic_https"]["disable_certificates"], json!(true));
        let automation = &document["apps"]["tls"]["automation"];
        assert_eq!(automation["policies"], json!([{ "on_demand": true }]));
        assert_eq!(
            automation["on_demand"]["permission"],
            json!({ "module": "http", "endpoint": "http://127.0.0.1:9123/ask" })
        );

        let internal = Options { internal_ca: true, ..ask.clone() };
        let (document, _) = render(&[], &internal);
        assert_eq!(
            document["apps"]["tls"]["automation"]["policies"][0]["issuers"],
            json!([{ "module": "internal" }])
        );

        // Without automatic HTTPS nothing is issued, whatever the ask setting says.
        let off = Options { automatic_https: false, ..ask };
        assert!(render(&[], &off).0["apps"].get("tls").is_none());
    }

    const HASH: &str = "$2a$10$N9qo8uLOickgx2ZMRZoMyeIjZAgcfl7p92ldGxad68LJZdL17lhWy";

    fn with_edge(host: &str, noindex: bool, basic_auth: bool) -> Route {
        let mut route = Route::new(host, &["10.0.0.1:80"]);
        route.edge.noindex = noindex;
        route.edge.basic_auth = basic_auth.then(|| contract::model::BasicAuth {
            username: "admin".into(),
            password_hash: HASH.into(),
        });
        route
    }

    fn handlers(document: &Value, host: &str) -> Vec<String> {
        let routes = document["apps"]["http"]["servers"]["engine"]["routes"].as_array().unwrap();
        let route = routes.iter().find(|r| r["match"][0]["host"][0] == host).unwrap();
        route["handle"]
            .as_array()
            .unwrap()
            .iter()
            .map(|handler| handler["handler"].as_str().unwrap().to_owned())
            .collect()
    }

    #[test]
    fn noindex_and_basic_auth_are_added_only_to_the_hosts_that_ask_for_them() {
        let routes = [
            with_edge("plain.example.com", false, false),
            with_edge("hidden.example.com", true, false),
            with_edge("locked.example.com", false, true),
            with_edge("both.example.com", true, true),
        ];
        let (document, skipped) = render(&routes, &options());
        assert!(skipped.is_empty());
        assert_eq!(handlers(&document, "plain.example.com"), ["reverse_proxy"]);
        assert_eq!(handlers(&document, "hidden.example.com"), ["headers", "reverse_proxy"]);
        assert_eq!(handlers(&document, "locked.example.com"), ["authentication", "reverse_proxy"]);
        // Headers first: the 401 of a locked host is not indexed either.
        assert_eq!(
            handlers(&document, "both.example.com"),
            ["headers", "authentication", "reverse_proxy"]
        );

        let text = document.to_string();
        assert_eq!(text.matches("X-Robots-Tag").count(), 2, "only the two hidden hosts");
        assert_eq!(text.matches("http_basic").count(), 2, "only the two locked hosts");
        let routes = document["apps"]["http"]["servers"]["engine"]["routes"].as_array().unwrap();
        let hidden = routes.iter().find(|r| r["match"][0]["host"][0] == "hidden.example.com");
        assert_eq!(
            hidden.unwrap()["handle"][0]["response"]["set"]["X-Robots-Tag"],
            json!(["noindex, nofollow"])
        );
        let locked = routes.iter().find(|r| r["match"][0]["host"][0] == "locked.example.com");
        let provider = &locked.unwrap()["handle"][0]["providers"]["http_basic"];
        assert_eq!(provider["accounts"], json!([{ "username": "admin", "password": HASH }]));
        assert_eq!(provider["hash"], json!({ "algorithm": "bcrypt" }));
    }

    #[test]
    fn noindex_hosts_hide_only_the_listed_hosts_of_a_workload() {
        let mut routes = [
            with_edge("a.apps.example.com", false, false),
            with_edge("shop.example.com", false, false),
        ];
        for route in &mut routes {
            route.edge.noindex_hosts = vec!["a.apps.example.com".into()];
        }
        let (document, skipped) = render(&routes, &options());
        assert!(skipped.is_empty());
        assert_eq!(handlers(&document, "a.apps.example.com"), ["headers", "reverse_proxy"]);
        assert_eq!(handlers(&document, "shop.example.com"), ["reverse_proxy"]);
        // `noindex: true` still covers every host.
        routes[1].edge.noindex = true;
        let (document, _) = render(&routes, &options());
        assert_eq!(handlers(&document, "shop.example.com"), ["headers", "reverse_proxy"]);
        // A bad entry leaves the route unserved rather than silently indexable.
        routes[0].edge.noindex_hosts = vec!["not a host".into()];
        let (_, skipped) = render(&routes, &options());
        assert_eq!(skipped, ["a.apps.example.com"]);
    }

    #[test]
    fn a_route_with_a_plain_password_is_skipped_rather_than_served() {
        let mut bad = with_edge("locked.example.com", false, true);
        bad.edge.basic_auth.as_mut().unwrap().password_hash = "hunter2".into();
        let (document, skipped) =
            render(&[bad, route("ok.example.com", &["10.0.0.1:80"])], &options());
        assert_eq!(skipped, ["locked.example.com"]);
        assert!(!document.to_string().contains("hunter2"));
        assert_eq!(handlers(&document, "ok.example.com"), ["reverse_proxy"]);
    }

    #[test]
    fn a_route_without_edge_options_renders_exactly_as_before() {
        let (document, _) = render(&[route("a.example.com", &["10.0.0.1:80"])], &options());
        let text = document.to_string();
        assert!(!text.contains("X-Robots-Tag") && !text.contains("authentication"));
        assert_eq!(handlers(&document, "a.example.com"), ["reverse_proxy"]);
    }
}
