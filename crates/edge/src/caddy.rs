// SPDX-License-Identifier: FSL-1.1-ALv2
//! Translates the routing table into Caddy's JSON configuration and loads it.

use crate::hop::{self, Link};
use crate::rules;
use contract::model::{ClientIpMode, Edge};
use serde_json::{Value, json};
use std::cmp::Ordering;

/// One domain name and the upstreams ("address:port") that serve it, with the edge options of the
/// workload that owns it (`spec.edge`; the default for a hand-written route).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Route {
    pub host: String,
    pub upstreams: Vec<String>,
    pub edge: Edge,
    /// `spec.client_ip_mode` of the owning workload (`Header` for a hand-written route).
    pub client_ip: ClientIpMode,
    /// Set for a host that only answers with a permanent redirect to this one
    /// (`spec.www_redirect`); nothing is proxied and nothing is woken for it.
    pub redirect: Option<String>,
}

impl Route {
    pub fn new(host: &str, upstreams: &[&str]) -> Self {
        Self {
            host: host.to_owned(),
            upstreams: upstreams.iter().map(|upstream| (*upstream).to_owned()).collect(),
            edge: Edge::default(),
            client_ip: ClientIpMode::Header,
            redirect: None,
        }
    }
}

#[derive(Debug, Clone, Default)]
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
    /// The transparent hop (`None`: no route may use it, transparent routes answer 503).
    pub hop: Option<Link>,
    /// Canonical CIDR ranges of the front proxies whose `X-Forwarded-For` Caddy believes
    /// (`ENGINE_TRUSTED_PROXIES`, see [`crate::trusted`]). Empty: nobody (header mode only; it
    /// must stay empty when the hop is used).
    pub trusted_proxies: Vec<String>,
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
        && route.redirect.as_deref().is_none_or(contract::model::valid_host)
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

/// What answers a transparent route while the hop cannot be used, and a host without a route.
fn unavailable() -> Value {
    json!({
        "handler": "static_response",
        "status_code": 503,
        "headers": { "Retry-After": ["30"], "Cache-Control": ["no-store"] },
        "body": "This site is temporarily unavailable.\n"
    })
}

fn reverse_proxy(dials: &[String], extra_request_headers: Option<Value>) -> Value {
    let upstreams: Vec<Value> = dials.iter().map(|dial| json!({ "dial": dial })).collect();
    let mut handler = json!({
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
    });
    if let Some(set) = extra_request_headers {
        handler["headers"] = json!({ "request": { "set": set } });
    }
    handler
}

/// The handler that sends the request on. A header route dials its containers. A transparent
/// route dials the hop with the token that names its containers (set, so a value sent by the
/// client is replaced), and without a usable hop it answers 503: never the header-mode path.
///
/// By default no `trusted_proxies` anywhere (server or handler): Caddy is the first hop, so it
/// deletes the client's `X-Forwarded-For` and sends its own, the peer address, which the hop reads.
/// Only a header route behind our own front proxy sets them (`Options::trusted_proxies`): Caddy
/// then works out the visitor (rightmost address that is not a trusted proxy, or the peer itself
/// when the peer is not trusted) and the app gets exactly `X-Forwarded-For: <visitor>` and
/// `X-Real-IP: <visitor>`, both set here so no client or proxy value survives. Caddy would
/// otherwise keep a trusted peer's list and append the proxy, and never sets `X-Real-IP` at all.
fn proxy_handler(route: &Route, options: &Options) -> Value {
    match route.client_ip {
        ClientIpMode::Header => reverse_proxy(
            &route.upstreams,
            (!options.trusted_proxies.is_empty()).then(|| {
                json!({
                    "X-Real-IP": ["{http.vars.client_ip}"],
                    "X-Forwarded-For": ["{http.vars.client_ip}"]
                })
            }),
        ),
        ClientIpMode::Transparent => {
            match options
                .hop
                .as_ref()
                .and_then(|link| Some((link, link.group_for(&route.upstreams)?)))
            {
                Some((link, group)) => reverse_proxy(
                    std::slice::from_ref(&link.dial),
                    Some(json!({ (hop::SIG_HEADER): [group.token] })),
                ),
                None => unavailable(),
            }
        }
    }
}

/// The hosts of transparent routes that cannot be served through the hop right now.
pub fn transparent_unavailable(routes: &[Route], options: &Options) -> Vec<String> {
    routes
        .iter()
        .filter(|route| is_valid(route) && route.client_ip == ClientIpMode::Transparent)
        .filter(|route| route.redirect.is_none())
        .filter(|route| {
            !options.hop.as_ref().is_some_and(|link| link.group_for(&route.upstreams).is_some())
        })
        .map(|route| route.host.clone())
        .collect()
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

    let mut routes: Vec<Value> = valid
        .iter()
        .map(|route| {
            // 308 keeps the method and body; `uri` is the path with the query.
            if let Some(target) = &route.redirect {
                let location = format!("{{http.request.scheme}}://{target}{{http.request.uri}}");
                return json!({
                    "match": [{ "host": [route.host] }],
                    "handle": [{
                        "handler": "static_response",
                        "status_code": 308,
                        "headers": { "Location": [location] }
                    }],
                    "terminal": true
                });
            }
            // Headers first, so that the 401 of the authentication carries them too. Maintenance
            // comes before the password: nothing behind it is reachable anyway.
            let mut handle: Vec<Value> = Vec::new();
            if route.edge.hides(&route.host) {
                handle.push(json!({
                    "handler": "headers",
                    "response": { "set": { "X-Robots-Tag": ["noindex, nofollow"] } }
                }));
            }
            handle.extend(rules::headers(&route.edge));
            handle.extend(route.edge.maintenance.as_ref().map(rules::maintenance));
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
            handle.extend(rules::redirects(&route.edge));
            handle.push(proxy_handler(route, options));
            json!({
                "match": [{ "host": [route.host] }],
                "handle": handle,
                "terminal": true
            })
        })
        .collect();
    // A host without a route, such as a stopped workload. Caddy's own answer is an empty 200, which
    // a visitor sees as a blank page and a search engine or an uptime check takes for a working site.
    routes.push(json!({ "handle": [unavailable()] }));

    let on_demand = options.automatic_https.then_some(options.on_demand_ask.as_ref()).flatten();
    let mut document = json!({
        "apps": { "http": { "servers": { "engine": {
            "listen": options.listen,
            "routes": routes,
            "errors": rules::error_pages(),
            "automatic_https": {
                "disable": !options.automatic_https,
                "disable_certificates": on_demand.is_some()
            }
        }}}}
    });
    if !options.trusted_proxies.is_empty() {
        let server = &mut document["apps"]["http"]["servers"]["engine"];
        server["trusted_proxies"] =
            json!({ "source": "static", "ranges": options.trusted_proxies });
        // Walk X-Forwarded-For from the right, skipping our own proxies: the visitor is the
        // first address that is not one of them, so a value the visitor prepended is ignored.
        server["trusted_proxies_strict"] = json!(1);
        server["client_ip_headers"] = json!(["X-Forwarded-For"]);
    }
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

/// Sends one JSON line per request to the edge's traffic listener ([`crate::traffic`]) over UDP,
/// so a slow or stopped listener never holds a request up. The visitor's address, every header and
/// the query string are removed by Caddy before the line leaves it.
pub fn enable_access_log(document: &mut Value, listener: std::net::SocketAddr) {
    const NAME: &str = "http.log.access.traffic";
    document["apps"]["http"]["servers"]["engine"]["logs"] =
        json!({ "default_logger_name": "traffic" });
    let delete = json!({ "filter": "delete" });
    document["logging"] = json!({ "logs": {
        "default": { "exclude": [NAME] },
        "traffic": {
            "include": [NAME],
            "writer": {
                "output": "net",
                "address": format!("udp/{listener}"),
                "soft_start": true
            },
            "encoder": {
                "format": "filter",
                "wrap": { "format": "json" },
                "fields": {
                    "request>remote_ip": delete,
                    "request>remote_port": delete,
                    "request>client_ip": delete,
                    "request>headers": delete,
                    "request>tls": delete,
                    "request>uri": { "filter": "regexp", "regexp": "[?#].*", "value": "" },
                    "resp_headers": delete,
                    "user_id": delete
                }
            }
        }
    }});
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
            hop: None,
            ..Default::default()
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
    fn a_host_without_a_route_is_answered_503_and_not_an_empty_200() {
        let (document, _) = render(&[route("a.example.com", &["10.0.0.1:80"])], &options());
        let routes = document["apps"]["http"]["servers"]["engine"]["routes"].as_array().unwrap();
        let last = routes.last().unwrap();
        assert!(last.get("match").is_none(), "it takes what no other route took");
        assert_eq!(last["handle"][0]["status_code"], 503);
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
                .filter_map(|route| Some(route["match"][0]["host"][0].as_str()?.to_owned()))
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
        assert_eq!(rendered.len(), 2, "the valid route and the answer for every other host");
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

    #[test]
    fn a_redirect_host_answers_308_with_path_and_query_and_proxies_nothing() {
        let mut bare = with_edge("a.example.com", true, true);
        bare.redirect = Some("www.a.example.com".into());
        let www = route("www.a.example.com", &["10.0.0.1:80"]);
        let (document, skipped) = render(&[bare.clone(), www], &options());
        assert!(skipped.is_empty());
        assert_eq!(handlers(&document, "a.example.com"), ["static_response"]);
        assert_eq!(handlers(&document, "www.a.example.com"), ["reverse_proxy"]);
        let answer = proxy_of(&document, "a.example.com");
        assert_eq!(answer["status_code"], 308);
        assert_eq!(
            answer["headers"]["Location"],
            json!(["{http.request.scheme}://www.a.example.com{http.request.uri}"])
        );
        bare.redirect = Some("evil.example.com/{env.KEY}".into());
        assert_eq!(render(&[bare], &options()).1, ["a.example.com"]);
    }

    const KEY: &str = "0123456789abcdef0123456789abcdef-test-key";

    fn transparent(host: &str, upstreams: &[&str]) -> Route {
        Route { client_ip: ClientIpMode::Transparent, ..Route::new(host, upstreams) }
    }

    fn with_hop(usable: bool) -> Options {
        let state = hop::parse_state("subnet=172.30.0.0/16\ngateway=172.30.0.1\n").unwrap();
        Options {
            hop: Some(Link {
                dial: "127.0.0.1:19280".into(),
                key: hop::Key::from_secret(KEY).unwrap(),
                state: usable.then_some(state),
            }),
            ..options()
        }
    }

    fn proxy_of(document: &Value, host: &str) -> Value {
        let routes = document["apps"]["http"]["servers"]["engine"]["routes"].as_array().unwrap();
        let route = routes.iter().find(|r| r["match"][0]["host"][0] == host).unwrap();
        route["handle"].as_array().unwrap().last().unwrap().clone()
    }

    #[test]
    fn a_transparent_route_dials_the_hop_with_the_token_of_its_containers() {
        let routes = [
            transparent("t.example.com", &["172.30.0.6:3000", "172.30.0.5:3000"]),
            route("h.example.com", &["127.0.0.1:40001"]),
        ];
        let options = with_hop(true);
        let (document, skipped) = render(&routes, &options);
        assert!(skipped.is_empty() && transparent_unavailable(&routes, &options).is_empty());

        let proxy = proxy_of(&document, "t.example.com");
        assert_eq!(proxy["handler"], "reverse_proxy");
        assert_eq!(proxy["upstreams"], json!([{ "dial": "127.0.0.1:19280" }]));
        let key = hop::Key::from_secret(KEY).unwrap();
        let signed = proxy["headers"]["request"]["set"][hop::SIG_HEADER][0].as_str().unwrap();
        let targets = ["172.30.0.5:3000".to_owned(), "172.30.0.6:3000".to_owned()];
        assert!(hop::verify(&key, &targets, signed), "the token names exactly these containers");
        assert!(!hop::verify(&key, &targets[..1], signed));
        // the containers themselves are not in the Caddy document; the key never is
        let text = document.to_string();
        assert!(!text.contains("172.30.0.5") && !text.contains(KEY));
        assert_eq!(text.matches(hop::SIG_HEADER).count(), 1, "only the transparent route");

        // the header route is exactly what it was, with no hop header
        let plain = proxy_of(&document, "h.example.com");
        assert_eq!(plain["upstreams"], json!([{ "dial": "127.0.0.1:40001" }]));
        assert!(plain.get("headers").is_none());
    }

    #[test]
    fn the_public_server_never_trusts_forwarded_headers() {
        // Caddy is the first hop: without trusted_proxies it replaces X-Forwarded-For with the
        // peer address, which is what the hop reads. A trusted range here would let a client
        // choose the address the container sees.
        let routes = [transparent("t.example.com", &["172.30.0.5:3000"])];
        for options in [with_hop(true), with_hop(false), options()] {
            let (document, _) = render(&routes, &options);
            let text = document.to_string();
            for forbidden in ["trusted_proxies", "client_ip_headers", "X-Forwarded-For"] {
                assert!(!text.contains(forbidden), "{forbidden}");
            }
        }
    }

    fn trusting(ranges: &[&str]) -> Options {
        Options { trusted_proxies: ranges.iter().map(|r| (*r).to_owned()).collect(), ..options() }
    }

    #[test]
    fn trusted_proxies_render_on_the_server_and_only_when_set() {
        let routes = [route("a.example.com", &["10.0.0.1:80"])];
        let (document, _) = render(&routes, &trusting(&["10.0.0.0/8", "fd00::/48"]));
        let server = &document["apps"]["http"]["servers"]["engine"];
        assert_eq!(
            server["trusted_proxies"],
            json!({ "source": "static", "ranges": ["10.0.0.0/8", "fd00::/48"] })
        );
        assert_eq!(server["trusted_proxies_strict"], json!(1));
        assert_eq!(server["client_ip_headers"], json!(["X-Forwarded-For"]));
        // the app gets exactly the visitor in both headers, never a value a client or proxy chose
        let set = &proxy_of(&document, "a.example.com")["headers"]["request"]["set"];
        for header in ["X-Real-IP", "X-Forwarded-For"] {
            assert_eq!(set[header], json!(["{http.vars.client_ip}"]), "{header}");
        }

        let (plain, _) = render(&routes, &options());
        let text = plain.to_string();
        for absent in ["trusted_proxies", "client_ip_headers", "X-Real-IP", "X-Forwarded-For"] {
            assert!(!text.contains(absent), "{absent}");
        }
        assert_eq!(plain, render(&routes, &trusting(&[])).0, "empty list is today's document");
    }

    #[test]
    fn without_a_usable_hop_a_transparent_route_answers_503_and_never_falls_back() {
        let routes = [
            transparent("t.example.com", &["172.30.0.5:3000"]),
            transparent("loopback.example.com", &["127.0.0.1:40001"]),
            transparent("outside.example.com", &["10.9.9.9:80"]),
            route("h.example.com", &["127.0.0.1:40002"]),
        ];
        // rules missing / hop not confirmed, hop switched off, and a route whose upstream is no
        // container of the engine network (a loopback upstream, the header-mode address)
        for options in [with_hop(false), options()] {
            let (document, _) = render(&routes, &options);
            for host in ["t.example.com", "loopback.example.com", "outside.example.com"] {
                let handler = proxy_of(&document, host);
                assert_eq!(handler["handler"], "static_response", "{host}");
                assert_eq!(handler["status_code"], 503);
            }
            assert_eq!(proxy_of(&document, "h.example.com")["handler"], "reverse_proxy");
            assert!(!document.to_string().contains("127.0.0.1:40001"));
            assert_eq!(transparent_unavailable(&routes, &options).len(), 3);
        }
        let (document, _) = render(&routes, &with_hop(true));
        assert_eq!(proxy_of(&document, "t.example.com")["handler"], "reverse_proxy");
        assert_eq!(proxy_of(&document, "loopback.example.com")["status_code"], 503);
        assert_eq!(proxy_of(&document, "outside.example.com")["status_code"], 503);
    }

    #[test]
    fn auth_and_robots_still_come_before_the_hop() {
        let mut locked = transparent("l.example.com", &["172.30.0.5:3000"]);
        locked.edge = with_edge("x", true, true).edge;
        let (document, _) = render(&[locked], &with_hop(false));
        assert_eq!(
            handlers(&document, "l.example.com"),
            ["headers", "authentication", "static_response"]
        );
    }
}
