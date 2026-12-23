// SPDX-License-Identifier: FSL-1.1-ALv2
//! Edge: keeps a Caddy server in line with the routing table in `engine.routes`.
//!
//! The table is read once, then re-read whenever Postgres sends `NOTIFY engine_routes`
//! (no polling), plus a slow resync as a safety net that also proves the edge is alive. Each time
//! the whole Caddy configuration is rebuilt and loaded through the admin API, which Caddy applies
//! without dropping connections. The permission endpoint for on-demand TLS lives in [`ask`].

pub mod ask;
pub mod caddy;
pub mod hop;
mod rules;
pub mod traffic;
pub mod trusted;
pub mod waker;

use ask::Hosts;
use caddy::{Options, Route};
use contract::model::{ClientIpMode, WwwRedirect};
use std::time::Duration;
use tokio_postgres::Client;
use waker::Waker;

pub struct Config {
    pub database_url: String,
    /// Base URL of Caddy's admin API, e.g. `http://127.0.0.1:2019`.
    pub admin_url: String,
    pub options: Options,
    /// The transparent hop (`ENGINE_HOP=true`); without it transparent routes answer 503.
    pub hop: Option<hop::Settings>,
    /// Re-read the routing table at least this often even when nothing was announced.
    pub resync: Duration,
}

/// Reads all routes from the database, each with the edge options of the workload that owns it.
pub async fn load_routes(client: &Client) -> Result<Vec<Route>, tokio_postgres::Error> {
    let rows = client
        .query(
            "SELECT r.host, r.upstreams, w.spec -> 'edge', w.spec ->> 'client_ip_mode',
                    w.spec -> 'www_redirect', w.hosts
             FROM engine.routes r LEFT JOIN engine.workloads w ON w.id = r.workload_id",
            &[],
        )
        .await?;
    Ok(rows
        .iter()
        .map(|row| {
            let mut route = route_of(row.get(0), row.get(1), row.get(2), row.get(3));
            let mode = row.get::<_, Option<serde_json::Value>>(4);
            let hosts = row.get::<_, Option<Vec<String>>>(5).unwrap_or_default();
            route.redirect = mode
                .and_then(|mode| serde_json::from_value::<WwwRedirect>(mode).ok())
                .and_then(|mode| mode.target(&route.host, &hosts));
            route
        })
        .collect())
}

/// A route with its `spec.edge` and `spec.client_ip_mode`. Options that cannot be read leave the
/// route without upstreams, so it is skipped: a route that should ask for a password, or get the
/// visitor's address as its peer, is never served without it.
fn route_of(
    host: String,
    upstreams: Vec<String>,
    edge: Option<serde_json::Value>,
    client_ip: Option<String>,
) -> Route {
    let edge = match edge.filter(|edge| !edge.is_null()) {
        None => Ok(Default::default()),
        Some(edge) => serde_json::from_value(edge).map_err(|error| error.to_string()),
    };
    let client_ip = match client_ip.as_deref() {
        None | Some("header") => Ok(ClientIpMode::Header),
        Some("transparent") => Ok(ClientIpMode::Transparent),
        Some(other) => Err(format!("unknown client_ip_mode {other:?}")),
    };
    match edge.and_then(|edge| Ok((edge, client_ip?))) {
        Ok((edge, client_ip)) => Route { host, upstreams, edge, client_ip, redirect: None },
        Err(error) => {
            eprintln!(
                "the edge options of {host} cannot be read, the route is not served: {error}"
            );
            Route {
                host,
                upstreams: Vec::new(),
                edge: Default::default(),
                client_ip: Default::default(),
                redirect: None,
            }
        }
    }
}

/// Rebuilds the Caddy configuration from the database and loads it. Returns the number of
/// routes that were valid and loaded. With a `waker` (scale to zero) the routes of sleeping
/// workloads point at it and Caddy's per-host counters are on; without one nothing differs.
pub async fn sync_once(
    client: &Client,
    http: &reqwest::Client,
    config: &Config,
    hosts: &Hosts,
    waker: Option<&Waker>,
    traffic: Option<&traffic::Collector>,
) -> Result<usize, String> {
    let mut routes = load_routes(client).await.map_err(|error| error.to_string())?;
    if let Some(waker) = waker {
        routes = waker.refresh(client, http, &config.admin_url, routes).await?;
    }
    let mut options = config.options.clone();
    if let Some(settings) = &config.hop {
        let wanted: Vec<&[String]> = routes
            .iter()
            .filter(|route| route.client_ip == ClientIpMode::Transparent && caddy::is_valid(route))
            .map(|route| route.upstreams.as_slice())
            .collect();
        options.hop = Some(settings.prepare(http, &wanted).await);
    }
    let unavailable = caddy::transparent_unavailable(&routes, &options);
    if !unavailable.is_empty() {
        eprintln!(
            "transparent client IP cannot be served, {} host(s) answer 503 (never header mode): {}",
            unavailable.len(),
            unavailable.join(", ")
        );
    }
    let (mut document, skipped) = caddy::render(&routes, &options);
    if waker.is_some() {
        caddy::enable_host_metrics(&mut document);
    }
    if let Some(traffic) = traffic {
        caddy::enable_access_log(&mut document, traffic.addr());
    }
    for host in &skipped {
        eprintln!("skipping invalid route: {host:?}");
    }
    // Before the load: a name that was just added must be allowed by the time its first client
    // arrives. A removed name stays allowed for the few milliseconds the load takes.
    hosts.replace(
        routes.iter().filter(|route| caddy::is_valid(route)).map(|r| r.host.clone()).collect(),
    );
    caddy::apply(http, &config.admin_url, &document).await?;
    Ok(routes.len() - skipped.len())
}

/// Syncs once, then again after every change notification and every `config.resync`. `hosts` is
/// kept current for the permission endpoint. Returns when the database connection ends (the
/// caller reconnects).
pub async fn run(config: &Config, hosts: &Hosts) -> Result<(), String> {
    run_with(config, hosts, None).await
}

/// [`run`] with scale to zero (the waker's listener is served by the caller). A wake request from
/// the waker is written to the database as soon as it arrives, without a sync.
pub async fn run_with(config: &Config, hosts: &Hosts, waker: Option<&Waker>) -> Result<(), String> {
    run_full(config, hosts, waker, None).await
}

/// [`run_with`] that also counts traffic (the collector's listener is served by the caller): what
/// it counted is written on every pass of this loop.
pub async fn run_full(
    config: &Config,
    hosts: &Hosts,
    waker: Option<&Waker>,
    traffic: Option<&traffic::Collector>,
) -> Result<(), String> {
    let (client, mut notified) = contract::listen(&config.database_url).await?;
    contract::check(&client).await?;
    client
        .batch_execute(&format!("LISTEN {}", contract::ROUTES_CHANNEL))
        .await
        .map_err(|error| error.to_string())?;

    let http = http_client()?;
    // LISTEN is active before the first read, so no change can fall between the two.
    loop {
        let loaded = sync_once(&client, &http, config, hosts, waker, traffic).await?;
        if let Some(traffic) = traffic
            && let Err(error) = traffic.flush(&client).await
        {
            eprintln!("cannot store traffic: {error}");
        }
        let detail = serde_json::json!({ "routes": loaded });
        if let Err(error) = contract::store::heartbeat(&client, "edge", &detail).await {
            eprintln!("heartbeat failed: {error}");
        }
        let deadline = tokio::time::Instant::now() + config.resync;
        loop {
            tokio::select! {
                () = wake_requested(waker) => {
                    let asked = waker.map(Waker::take_requests).unwrap_or_default();
                    if asked.is_empty() {
                        continue;
                    }
                    if let Err(error) = contract::store::touch_active(&client, &asked).await {
                        eprintln!("cannot record a wake request: {error}");
                    }
                }
                result = tokio::time::timeout_at(deadline, notified.recv()) => {
                    match result {
                        Ok(None) => return Err("database connection closed".into()),
                        // coalesce bursts into one sync
                        Ok(Some(_)) => while notified.try_recv().is_ok() {},
                        Err(_) => {}
                    }
                    break;
                }
            }
        }
    }
}

/// The client for Caddy's admin API. No connection is kept between requests: Caddy closes an idle
/// one after 60 s, which is also the default resync, and a load sent into that close fails.
fn http_client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder().pool_max_idle_per_host(0).build().map_err(|error| error.to_string())
}

/// Completes when the waker wants a workload woken; never without one.
async fn wake_requested(waker: Option<&Waker>) {
    match waker {
        Some(waker) => waker.woken().await,
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn scale_to_zero_off_leaves_the_caddy_document_exactly_as_rendered() {
        let routes = [Route::new("a.example.com", &["10.0.0.1:80"])];
        let (plain, _) = caddy::render(&routes, &options());
        assert!(plain["apps"]["http"].get("metrics").is_none());
        assert!(!plain.to_string().contains("9124"));
        // With it on, the only difference to the document is Caddy's per-host counters.
        let mut with_counters = plain.clone();
        caddy::enable_host_metrics(&mut with_counters);
        assert_eq!(
            with_counters["apps"]["http"]["metrics"],
            serde_json::json!({ "per_host": true })
        );
        with_counters["apps"]["http"].as_object_mut().unwrap().remove("metrics");
        assert_eq!(with_counters.to_string(), plain.to_string());
    }

    #[test]
    fn unreadable_edge_options_make_the_route_unservable() {
        let route = route_of(
            "a.example.com".into(),
            vec!["10.0.0.1:80".into()],
            Some(serde_json::json!({ "basic_auth": { "username": "u" } })),
            None,
        );
        assert!(route.upstreams.is_empty() && !caddy::is_valid(&route));
        let plain = route_of("a.example.com".into(), vec!["10.0.0.1:80".into()], None, None);
        assert!(caddy::is_valid(&plain) && plain.edge == Default::default());
        let null = route_of(
            "a.example.com".into(),
            vec!["10.0.0.1:80".into()],
            Some(serde_json::Value::Null),
            None,
        );
        assert!(caddy::is_valid(&null));
    }

    #[test]
    fn the_client_ip_mode_of_a_route_is_read_and_an_unknown_one_makes_it_unservable() {
        let mode = |value: Option<&str>| {
            route_of(
                "a.example.com".into(),
                vec!["10.0.0.1:80".into()],
                None,
                value.map(Into::into),
            )
        };
        assert_eq!(mode(None).client_ip, ClientIpMode::Header, "hand-written route");
        assert_eq!(mode(Some("header")).client_ip, ClientIpMode::Header);
        assert_eq!(mode(Some("transparent")).client_ip, ClientIpMode::Transparent);
        assert!(mode(Some("proxy")).upstreams.is_empty());
    }

    /// Caddy closes an idle admin connection after 60 s, the default resync interval, so a load
    /// sent on a kept connection can meet the close. The stand-in closes on the second request.
    #[tokio::test]
    async fn a_load_never_reuses_a_connection_caddy_may_be_closing() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let admin = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                tokio::spawn(async move {
                    let mut request = [0u8; 2048];
                    let _ = stream.read(&mut request).await;
                    let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n").await;
                    let _ = stream.read(&mut request).await;
                });
            }
        });
        let http = http_client().unwrap();
        for _ in 0..2 {
            caddy::apply(&http, &admin, &serde_json::json!({})).await.unwrap();
        }
    }
}
