// SPDX-License-Identifier: FSL-1.1-ALv2
//! Scale to zero, edge side (docs/scale-to-zero.md), behind `ENGINE_SLEEP=true`. With the flag off
//! none of this runs: no listener, no extra query, no change to the Caddy configuration.
//!
//! Two jobs, both inside the one edge process and without a thread or a timer of their own:
//!
//! - **Activity.** On each sync the edge reads Caddy's per-host request counters (the admin API's
//!   Prometheus text, streamed and filtered line by line) and touches `last_active_at` of every
//!   workload whose counter moved or that has a request in flight.
//! - **The waker.** Routes of a sleeping workload point at a small loopback listener. It answers a
//!   browser at once with a static "waking up" page that reloads itself, holds any other client for
//!   up to [`HOLD`], asks for the wake (the sync loop writes it; the controller starts the kept
//!   container) and forwards the held request to the app once the routing table says it is awake.
//!   A host the routing table does not serve as a sleep-capable workload gets 404 and wakes nothing.

use crate::caddy::Route;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::{Request, State};
use axum::http::header::{self, HeaderName, HeaderValue};
use axum::http::{Method, StatusCode};
use axum::response::Response;
use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;
use tokio::sync::{Notify, Semaphore, watch};
use tokio::time::{Instant, timeout_at};
use tokio_postgres::Client;

/// How long a client that is not a browser waits for the app to wake before it gets a 503.
pub const HOLD: Duration = Duration::from_secs(10);
/// Largest request body the waker holds; a bigger one gets 413 (the client can retry once awake).
pub const MAX_BODY: usize = 1 << 20;
/// Largest response the waker passes on. The first request after a wake is small in practice and
/// later ones do not come through here, so the waker never streams.
pub const MAX_RESPONSE: usize = 1 << 20;
/// Requests held or forwarded at the same time, over all workloads. More get 503.
pub const MAX_HELD: usize = 8;
/// The same workload is asked to wake at most this often, however many requests arrive.
const WAKE_GAP: Duration = Duration::from_secs(2);
const DEFAULT_LISTEN: &str = "127.0.0.1:9124";

const SPLASH: &str = "<!doctype html><html lang=en><meta charset=utf-8>\
<meta http-equiv=refresh content=1><meta name=viewport content=\"width=device-width,initial-scale=1\">\
<title>Waking up</title>\
<body style=\"font:16px system-ui,sans-serif;display:grid;place-items:center;min-height:100vh;margin:0\">\
<p>This app was asleep and is waking up. This page reloads by itself.</p></body></html>";

#[derive(Debug, Clone)]
pub struct Settings {
    pub listen: SocketAddr,
}

impl Settings {
    /// `Ok(None)` unless `ENGINE_SLEEP=true`. The listen address (`ENGINE_WAKER_LISTEN`) must be
    /// on loopback: the waker forwards to apps and must only be reachable through Caddy.
    pub fn from_env() -> Result<Option<Self>, String> {
        if std::env::var("ENGINE_SLEEP").as_deref() != Ok("true") {
            return Ok(None);
        }
        let text = std::env::var("ENGINE_WAKER_LISTEN").unwrap_or_else(|_| DEFAULT_LISTEN.into());
        let listen: SocketAddr = text
            .parse()
            .map_err(|_| format!("ENGINE_WAKER_LISTEN must be an address like {DEFAULT_LISTEN}"))?;
        if !listen.ip().is_loopback() {
            return Err("ENGINE_WAKER_LISTEN must be a loopback address".into());
        }
        Ok(Some(Self { listen }))
    }
}

/// What the routing table says about one host of a sleep-capable workload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub workload: String,
    pub asleep: bool,
    /// The workload's upstream (`address:port`), where a held request is forwarded once awake.
    pub upstream: Option<String>,
}

#[derive(Default)]
struct Wakes {
    last: HashMap<String, Instant>,
    pending: Vec<String>,
}

struct Inner {
    /// Where routes of sleeping workloads point (this listener's address).
    addr: String,
    hold: Duration,
    entries: RwLock<HashMap<String, Entry>>,
    changes: watch::Sender<u64>,
    wakes: Mutex<Wakes>,
    signal: Notify,
    held: Semaphore,
    /// What the request counters showed at the previous sync; `None` before the first one.
    seen: Mutex<Option<Seen>>,
    http: reqwest::Client,
}

#[derive(Clone)]
pub struct Waker(Arc<Inner>);

fn locked<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl Waker {
    /// `addr` is the address the listener is bound to.
    pub fn new(addr: String) -> Self {
        Self::with_hold(addr, HOLD)
    }

    pub fn with_hold(addr: String, hold: Duration) -> Self {
        let http = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(2))
            .timeout(Duration::from_secs(30))
            // An idle pooled connection is an open connection to the app: the controller would
            // count it as somebody being connected and keep the app awake for another idle period.
            .pool_max_idle_per_host(0)
            .build()
            .unwrap_or_default();
        Self(Arc::new(Inner {
            addr,
            hold,
            entries: RwLock::default(),
            changes: watch::channel(0).0,
            wakes: Mutex::default(),
            signal: Notify::new(),
            held: Semaphore::new(MAX_HELD),
            seen: Mutex::default(),
            http,
        }))
    }

    pub fn addr(&self) -> &str {
        &self.0.addr
    }

    pub fn router(&self) -> Router {
        Router::new().fallback(handle).with_state(self.clone())
    }

    fn entry(&self, host: &str) -> Option<Entry> {
        self.0.entries.read().unwrap_or_else(|poisoned| poisoned.into_inner()).get(host).cloned()
    }

    /// Replaces the table and wakes the requests that wait for a change of it.
    pub fn replace(&self, entries: HashMap<String, Entry>) {
        *self.0.entries.write().unwrap_or_else(|poisoned| poisoned.into_inner()) = entries;
        self.0.changes.send_modify(|version| *version += 1);
    }

    /// Asks for a wake of `workload`: remembered for the sync loop, at most once per [`WAKE_GAP`].
    pub fn request_wake(&self, workload: &str) {
        {
            let mut wakes = locked(&self.0.wakes);
            if wakes.last.get(workload).is_some_and(|at| at.elapsed() < WAKE_GAP) {
                return;
            }
            wakes.last.retain(|_, at| at.elapsed() < WAKE_GAP * 30); // bounded by the known hosts
            wakes.last.insert(workload.to_owned(), Instant::now());
            wakes.pending.push(workload.to_owned());
        }
        self.0.signal.notify_one();
    }

    /// Completes when a wake was requested.
    pub async fn woken(&self) {
        self.0.signal.notified().await;
    }

    pub fn take_requests(&self) -> Vec<String> {
        std::mem::take(&mut locked(&self.0.wakes).pending)
    }

    /// One sync step, called with the routes just read: loads the hosts of sleep-capable
    /// workloads, touches the ones that had traffic, updates the waker's table and returns the
    /// routes with the sleeping hosts pointed at the waker.
    pub async fn refresh(
        &self,
        client: &Client,
        http: &reqwest::Client,
        admin_url: &str,
        mut routes: Vec<Route>,
    ) -> Result<Vec<Route>, String> {
        let rows = client
            .query(
                "SELECT r.host, r.workload_id, w.asleep, r.upstreams[1]
                 FROM engine.routes r JOIN engine.workloads w ON w.id = r.workload_id
                 WHERE w.sleep_after_secs IS NOT NULL OR w.asleep",
                &[],
            )
            .await
            .map_err(|error| error.to_string())?;
        // A redirect is answered by Caddy: it is no activity and must wake nothing.
        let redirected: HashSet<&str> =
            routes.iter().filter(|r| r.redirect.is_some()).map(|r| r.host.as_str()).collect();
        let entries: HashMap<String, Entry> = rows
            .iter()
            .filter(|row| !redirected.contains(row.get::<_, &str>(0)))
            .map(|row| {
                let host: String = row.get(0);
                let entry =
                    Entry { workload: row.get(1), asleep: row.get(2), upstream: row.get(3) };
                (host.to_ascii_lowercase(), entry)
            })
            .collect();
        if !entries.is_empty() {
            let wanted: HashSet<&str> = entries.keys().map(String::as_str).collect();
            match read_activity(http, admin_url, &wanted).await {
                Ok(counters) => {
                    let previous = locked(&self.0.seen).take();
                    let (seen, active) = active_workloads(previous.as_ref(), &counters, &entries);
                    *locked(&self.0.seen) = Some(seen);
                    if active.is_empty() {
                        // nothing moved
                    } else if let Err(error) = contract::store::touch_active(client, &active).await
                    {
                        eprintln!("cannot record activity: {error}");
                    }
                }
                Err(error) => eprintln!("cannot read caddy's request counters: {error}"),
            }
        } else {
            *locked(&self.0.seen) = None; // nothing to watch; start over when something is
        }
        for route in &mut routes {
            if entries.get(&route.host.to_ascii_lowercase()).is_some_and(|entry| entry.asleep) {
                route.upstreams = vec![self.0.addr.clone()];
                // The waker is a local service, not a container: it is served directly.
                route.client_ip = Default::default();
            }
        }
        self.replace(entries);
        Ok(routes)
    }
}

// --- request counters -------------------------------------------------------------------------

#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct Activity {
    pub requests: f64,
    pub in_flight: f64,
}

/// The parts of Caddy's `/metrics` the edge needs.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Counters {
    pub hosts: HashMap<String, Activity>,
    /// When Caddy last applied a changed configuration. Caddy keeps its request counters per
    /// loaded configuration, so they start from zero at every such load; this value tells the two
    /// cases apart (a counter that grew, a counter that was reset and grew again).
    pub loaded_at: Option<f64>,
}

/// What one sync saw, kept for the next.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Seen {
    pub loaded_at: Option<f64>,
    pub totals: HashMap<String, f64>,
}

#[derive(Debug, PartialEq)]
enum Metric {
    Requests,
    InFlight,
    LoadedAt,
}

const LOADED_AT: &str = "caddy_config_last_reload_success_timestamp_seconds ";

/// `caddy_http_requests_total{handler="x",host="a.example.com",server="engine"} 12` becomes
/// (`Requests`, `a.example.com`, 12); the configuration timestamp has no host. Every other line
/// is `None`.
fn scan_line(line: &str) -> Option<(Metric, &str, f64)> {
    if let Some(value) = line.strip_prefix(LOADED_AT) {
        return Some((Metric::LoadedAt, "", value.split_whitespace().next()?.parse().ok()?));
    }
    let (metric, rest) = if let Some(rest) = line.strip_prefix("caddy_http_requests_total{") {
        (Metric::Requests, rest)
    } else {
        (Metric::InFlight, line.strip_prefix("caddy_http_requests_in_flight{")?)
    };
    let (labels, value) = rest.split_once("} ")?;
    let host = labels.split_once("host=\"")?.1.split('"').next()?;
    let value = value.split_whitespace().next()?.parse().ok()?;
    Some((metric, host, value))
}

/// Longest line the scanner keeps; the rest of a longer one is dropped (such a line is not ours).
const MAX_LINE: usize = 16 << 10;

/// One attempt; a connection that Caddy closed while it sat idle in the pool fails the first send.
async fn read_once(
    http: &reqwest::Client,
    url: &str,
    wanted: &HashSet<&str>,
) -> Result<Counters, String> {
    let mut response = http.get(url).send().await.map_err(|error| format!("{error:?}"))?;
    if !response.status().is_success() {
        return Err(format!("caddy answered {}", response.status()));
    }
    let mut found = Counters::default();
    let mut line: Vec<u8> = Vec::new();
    let mut take = |line: &[u8]| {
        let Some((metric, host, value)) = std::str::from_utf8(line).ok().and_then(scan_line) else {
            return;
        };
        if matches!(metric, Metric::LoadedAt) {
            found.loaded_at = Some(value);
        } else if wanted.contains(host) {
            let activity = found.hosts.entry(host.to_owned()).or_default();
            match metric {
                Metric::InFlight => activity.in_flight += value,
                _ => activity.requests += value,
            }
        }
    };
    while let Some(chunk) = response.chunk().await.map_err(|error| error.to_string())? {
        for byte in chunk {
            if byte == b'\n' {
                take(&line);
                line.clear();
            } else if line.len() < MAX_LINE {
                line.push(byte);
            }
        }
    }
    take(&line);
    Ok(found)
}

/// Reads `/metrics` of Caddy's admin API as a stream and keeps the counters of `wanted` hosts. At
/// no time more than one chunk and one line are in memory, whatever the size of the page.
pub async fn read_activity(
    http: &reqwest::Client,
    admin_url: &str,
    wanted: &HashSet<&str>,
) -> Result<Counters, String> {
    let url = format!("{}/metrics", admin_url.trim_end_matches('/'));
    match read_once(http, &url, wanted).await {
        Ok(found) => Ok(found),
        Err(_) => read_once(http, &url, wanted).await,
    }
}

/// The workloads that had traffic since the previous sync, and what to remember for the next. The
/// first sync (`previous` is `None`) only records, so a restart of the edge touches nothing. A
/// request in flight (a stream, a held request) counts as activity on every sync.
pub fn active_workloads(
    previous: Option<&Seen>,
    counters: &Counters,
    entries: &HashMap<String, Entry>,
) -> (Seen, Vec<String>) {
    let mut totals: HashMap<String, f64> = HashMap::new();
    let mut busy: HashSet<&str> = HashSet::new();
    for (host, entry) in entries {
        let seen = counters.hosts.get(host).copied().unwrap_or_default();
        *totals.entry(entry.workload.clone()).or_default() += seen.requests;
        if seen.in_flight > 0.0 {
            busy.insert(entry.workload.as_str());
        }
    }
    let moved = |workload: &str, total: f64| match previous {
        None => false,
        // A new configuration was loaded since: the counter counts from zero.
        Some(before) if before.loaded_at != counters.loaded_at => total > 0.0,
        Some(before) => before.totals.get(workload).is_some_and(|was| *was != total),
    };
    let mut active: Vec<String> = totals
        .iter()
        .filter(|(workload, total)| busy.contains(workload.as_str()) || moved(workload, **total))
        .map(|(workload, _)| workload.clone())
        .collect();
    active.sort();
    (Seen { loaded_at: counters.loaded_at, totals }, active)
}

// --- the listener -----------------------------------------------------------------------------

/// `Host` header value to table key: lower case, without a port.
pub fn host_of(value: &str) -> Option<String> {
    let host = match value.rsplit_once(':') {
        Some((host, port)) if port.bytes().all(|b| b.is_ascii_digit()) => host,
        _ => value,
    };
    (!host.is_empty() && host.len() <= 253).then(|| host.to_ascii_lowercase())
}

/// A browser asks for HTML; it gets the splash page instead of waiting.
pub fn wants_html(accept: Option<&str>) -> bool {
    accept.is_some_and(|accept| accept.to_ascii_lowercase().contains("text/html"))
}

/// A declared body size above the cap is refused without reading any of it.
pub fn declared_too_large(content_length: Option<&str>) -> bool {
    content_length
        .and_then(|value| value.trim().parse::<u64>().ok())
        .is_some_and(|n| n > MAX_BODY as u64)
}

fn is_hop_by_hop(name: &str) -> bool {
    matches!(
        name,
        "connection"
            | "keep-alive"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "proxy-connection"
            | "te"
            | "trailer"
            | "transfer-encoding"
            | "upgrade"
            | "content-length"
    )
}

fn reply(status: StatusCode, content_type: &'static str, body: &'static str) -> Response {
    let mut response = Response::new(Body::from(body));
    *response.status_mut() = status;
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        HeaderName::from_static("x-content-type-options"),
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(header::REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("default-src 'none'; style-src 'unsafe-inline'"),
    );
    response
}

fn retry_later(status: StatusCode, body: &'static str) -> Response {
    let mut response = reply(status, "text/plain; charset=utf-8", body);
    response.headers_mut().insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
    response
}

fn plain(status: StatusCode, body: &'static str) -> Response {
    reply(status, "text/plain; charset=utf-8", body)
}

fn header_text(request: &Request, name: HeaderName) -> Option<&str> {
    request.headers().get(name).and_then(|value| value.to_str().ok())
}

async fn handle(State(waker): State<Waker>, request: Request) -> Response {
    let Some(host) = header_text(&request, header::HOST).and_then(host_of) else {
        return plain(StatusCode::NOT_FOUND, "not found\n");
    };
    // Nothing happens for a host the routing table does not serve as a sleep-capable workload.
    let Some(entry) = waker.entry(&host) else {
        return plain(StatusCode::NOT_FOUND, "not found\n");
    };
    if entry.asleep {
        waker.request_wake(&entry.workload);
        if wants_html(header_text(&request, header::ACCEPT)) {
            return retry_later_html();
        }
    }
    if declared_too_large(header_text(&request, header::CONTENT_LENGTH)) {
        return plain(StatusCode::PAYLOAD_TOO_LARGE, "request body too large to hold\n");
    }
    let Ok(_permit) = waker.0.held.try_acquire() else {
        return retry_later(StatusCode::SERVICE_UNAVAILABLE, "too many requests are waiting\n");
    };
    let (parts, body) = request.into_parts();
    // A slow sender must not hold a place for ever either.
    let body = match timeout_at(Instant::now() + waker.0.hold, to_bytes(body, MAX_BODY)).await {
        Ok(Ok(body)) => body,
        Ok(Err(_)) => {
            return plain(StatusCode::PAYLOAD_TOO_LARGE, "request body too large to hold\n");
        }
        Err(_) => return plain(StatusCode::REQUEST_TIMEOUT, "request body too slow\n"),
    };

    // Subscribe before the first look at the table, so a change in between cannot be missed.
    let mut changes = waker.0.changes.subscribe();
    let deadline = Instant::now() + waker.0.hold;
    let upstream = loop {
        match waker.entry(&host) {
            None => return plain(StatusCode::NOT_FOUND, "not found\n"),
            Some(entry) if !entry.asleep => break entry.upstream,
            Some(_) => {}
        }
        if !matches!(timeout_at(deadline, changes.changed()).await, Ok(Ok(()))) {
            return retry_later(StatusCode::SERVICE_UNAVAILABLE, "still waking up, retry\n");
        }
    };
    let Some(upstream) = upstream else {
        return plain(StatusCode::BAD_GATEWAY, "no upstream\n");
    };
    forward(&waker, &upstream, &parts.method, &parts.uri, &parts.headers, body.to_vec()).await
}

fn retry_later_html() -> Response {
    let mut response = reply(StatusCode::SERVICE_UNAVAILABLE, "text/html; charset=utf-8", SPLASH);
    response.headers_mut().insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
    response
}

async fn forward(
    waker: &Waker,
    upstream: &str,
    method: &Method,
    uri: &axum::http::Uri,
    headers: &axum::http::HeaderMap,
    body: Vec<u8>,
) -> Response {
    let path = uri.path_and_query().map_or("/", |path| path.as_str());
    let mut call = waker.0.http.request(method.clone(), format!("http://{upstream}{path}"));
    for (name, value) in headers {
        if !is_hop_by_hop(name.as_str()) {
            call = call.header(name, value);
        }
    }
    let Ok(mut answer) = call.body(body).send().await else {
        return plain(StatusCode::BAD_GATEWAY, "the app did not answer\n");
    };
    let (status, answer_headers) = (answer.status(), answer.headers().clone());
    let mut collected: Vec<u8> = Vec::new();
    loop {
        match answer.chunk().await {
            Ok(Some(chunk)) if collected.len() + chunk.len() <= MAX_RESPONSE => {
                collected.extend_from_slice(&chunk);
            }
            Ok(None) => break,
            _ => return plain(StatusCode::BAD_GATEWAY, "the answer could not be passed on\n"),
        }
    }
    let mut response = Response::new(Body::from(collected));
    *response.status_mut() = status;
    for (name, value) in &answer_headers {
        if !is_hop_by_hop(name.as_str()) {
            response.headers_mut().append(name.clone(), value.clone());
        }
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn host_header_becomes_a_table_key() {
        assert_eq!(host_of("App.Example.com:8080").as_deref(), Some("app.example.com"));
        assert_eq!(host_of("app.example.com").as_deref(), Some("app.example.com"));
        assert_eq!(host_of(""), None);
        assert_eq!(host_of(":80"), None);
    }

    #[test]
    fn browsers_get_the_splash_page_and_other_clients_are_held() {
        assert!(wants_html(Some("text/html,application/xhtml+xml,*/*;q=0.8")));
        assert!(wants_html(Some("TEXT/HTML")));
        assert!(!wants_html(Some("application/json")));
        assert!(!wants_html(Some("*/*")));
        assert!(!wants_html(None));
    }

    #[test]
    fn bodies_above_the_cap_are_refused() {
        assert!(!declared_too_large(None));
        assert!(!declared_too_large(Some("1048576")));
        assert!(declared_too_large(Some("1048577")));
        assert!(!declared_too_large(Some("garbage")));
    }

    #[test]
    fn counter_lines_are_filtered_by_name_and_host() {
        let requests = r#"caddy_http_requests_total{handler="subroute",host="a.example.com",server="engine"} 12"#;
        assert_eq!(scan_line(requests), Some((Metric::Requests, "a.example.com", 12.0)));
        let open = r#"caddy_http_requests_in_flight{handler="subroute",host="a.example.com",server="engine"} 1"#;
        assert_eq!(scan_line(open), Some((Metric::InFlight, "a.example.com", 1.0)));
        assert_eq!(scan_line("# TYPE caddy_http_requests_total counter"), None);
        assert_eq!(scan_line(r#"caddy_http_request_duration_seconds_count{host="a"} 1"#), None);
        assert_eq!(scan_line(r#"caddy_http_requests_total{handler="x",server="engine"} 3"#), None);
    }

    fn entries() -> HashMap<String, Entry> {
        let entry = |workload: &str| Entry {
            workload: workload.into(),
            asleep: false,
            upstream: Some("127.0.0.1:1".into()),
        };
        HashMap::from([
            ("a.example.com".to_owned(), entry("a")),
            ("a2.example.com".to_owned(), entry("a")),
            ("b.example.com".to_owned(), entry("b")),
        ])
    }

    fn counters(a: f64, b: f64, b_open: f64, loaded_at: f64) -> Counters {
        Counters {
            hosts: HashMap::from([
                ("a.example.com".to_owned(), Activity { requests: a, in_flight: 0.0 }),
                ("b.example.com".to_owned(), Activity { requests: b, in_flight: b_open }),
            ]),
            loaded_at: Some(loaded_at),
        }
    }

    #[test]
    fn activity_is_a_moved_counter_or_an_open_connection_and_never_the_first_look() {
        let (first, active) = active_workloads(None, &counters(5.0, 7.0, 0.0, 1.0), &entries());
        assert!(active.is_empty(), "the first sync only records");
        let same = counters(5.0, 7.0, 0.0, 1.0);
        let (second, active) = active_workloads(Some(&first), &same, &entries());
        assert!(active.is_empty(), "nothing moved");
        let (_, active) =
            active_workloads(Some(&second), &counters(6.0, 7.0, 0.0, 1.0), &entries());
        assert_eq!(active, ["a"]);
        let (_, active) =
            active_workloads(Some(&second), &counters(5.0, 7.0, 1.0, 1.0), &entries());
        assert_eq!(active, ["b"], "an open connection counts");
    }

    #[test]
    fn a_reload_resets_caddys_counters_and_must_not_look_like_traffic_or_hide_it() {
        let (before, _) = active_workloads(None, &counters(5.0, 7.0, 0.0, 1.0), &entries());
        // Reloaded (new timestamp), counters back at zero: no traffic.
        let (_, active) =
            active_workloads(Some(&before), &counters(0.0, 0.0, 0.0, 2.0), &entries());
        assert!(active.is_empty(), "a reset is not activity");
        // Reloaded, then exactly as many requests as before: still traffic.
        let (_, active) =
            active_workloads(Some(&before), &counters(5.0, 0.0, 0.0, 2.0), &entries());
        assert_eq!(active, ["a"]);
    }

    #[test]
    fn the_timestamp_and_the_counters_are_read_from_one_page() {
        let stamp = "caddy_config_last_reload_success_timestamp_seconds 1.766250263e+09";
        assert_eq!(scan_line(stamp), Some((Metric::LoadedAt, "", 1.766250263e9)));
        assert_eq!(scan_line("caddy_config_last_reload_successful 1"), None);
    }

    #[tokio::test]
    async fn wakes_are_remembered_once_per_gap_and_the_table_is_bounded() {
        let waker = Waker::new("127.0.0.1:1".into());
        waker.request_wake("app");
        waker.request_wake("app");
        waker.request_wake("other");
        let mut asked = waker.take_requests();
        asked.sort();
        assert_eq!(asked, ["app", "other"]);
        assert!(waker.take_requests().is_empty());
    }

    async fn serve(waker: &Waker) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        tokio::spawn(axum::serve(listener, waker.router()).into_future());
        address
    }

    async fn app() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else { return };
                tokio::spawn(async move {
                    let mut request = [0u8; 2048];
                    let _ = stream.read(&mut request).await;
                    let reply =
                        "HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello";
                    let _ = stream.write_all(reply.as_bytes()).await;
                });
            }
        });
        address
    }

    fn table(asleep: bool, upstream: &str) -> HashMap<String, Entry> {
        HashMap::from([(
            "app.example.com".to_owned(),
            Entry { workload: "app".into(), asleep, upstream: Some(upstream.into()) },
        )])
    }

    #[tokio::test]
    async fn the_listener_splashes_holds_refuses_and_forwards() {
        let waker = Waker::with_hold("127.0.0.1:1".into(), Duration::from_millis(600));
        let listener = serve(&waker).await;
        let upstream = app().await;
        waker.replace(table(true, &upstream));
        let client = reqwest::Client::new();
        let get =
            |host: &'static str| client.get(format!("http://{listener}/")).header("Host", host);

        let unknown = get("stranger.example.com").send().await.unwrap();
        assert_eq!(unknown.status(), 404);
        assert!(waker.take_requests().is_empty(), "an unknown host wakes nothing");

        let began = std::time::Instant::now();
        let page = get("app.example.com").header("Accept", "text/html").send().await.unwrap();
        assert!(began.elapsed() < Duration::from_millis(300), "the splash page is immediate");
        assert_eq!(page.status(), 503);
        assert_eq!(page.headers()["retry-after"], "1");
        let page = page.text().await.unwrap();
        assert!(page.contains("waking up") && page.contains("http-equiv=refresh content=1"));
        assert_eq!(waker.take_requests(), ["app"]);

        let large = client
            .post(format!("http://{listener}/"))
            .header("Host", "app.example.com")
            .body(vec![0u8; MAX_BODY + 1])
            .send()
            .await
            .unwrap();
        assert_eq!(large.status(), 413);

        // Held, never woken: 503 with Retry-After once the hold ends.
        let held = get("app.example.com").send().await.unwrap();
        assert_eq!(held.status(), 503);
        assert_eq!(held.headers()["retry-after"], "1");

        // Held, then the table says awake: the request is forwarded and the app's answer returned.
        let flipper = {
            let waker = waker.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(150)).await;
                waker.replace(table(false, &upstream));
            })
        };
        let answered = get("app.example.com").send().await.unwrap();
        flipper.await.unwrap();
        assert_eq!(answered.status(), 200);
        assert_eq!(answered.text().await.unwrap(), "hello");
    }
}
