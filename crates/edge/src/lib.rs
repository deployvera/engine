// SPDX-License-Identifier: AGPL-3.0-only
//! Edge: keeps a Caddy server in line with the routing table in `engine.routes`.
//!
//! The table is read once, then re-read whenever Postgres sends `NOTIFY engine_routes`
//! (no polling), plus a slow resync as a safety net that also proves the edge is alive. Each time
//! the whole Caddy configuration is rebuilt and loaded through the admin API, which Caddy applies
//! without dropping connections. The permission endpoint for on-demand TLS lives in [`ask`].

pub mod ask;
pub mod caddy;
pub mod waker;

use ask::Hosts;
use caddy::{Options, Route};
use std::time::Duration;
use tokio_postgres::Client;
use waker::Waker;

pub struct Config {
    pub database_url: String,
    /// Base URL of Caddy's admin API, e.g. `http://127.0.0.1:2019`.
    pub admin_url: String,
    pub options: Options,
    /// Re-read the routing table at least this often even when nothing was announced.
    pub resync: Duration,
}

/// Reads all routes from the database.
pub async fn load_routes(client: &Client) -> Result<Vec<Route>, tokio_postgres::Error> {
    let rows = client.query("SELECT host, upstreams FROM engine.routes", &[]).await?;
    Ok(rows.iter().map(|row| Route { host: row.get(0), upstreams: row.get(1) }).collect())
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
) -> Result<usize, String> {
    let mut routes = load_routes(client).await.map_err(|error| error.to_string())?;
    if let Some(waker) = waker {
        routes = waker.refresh(client, http, &config.admin_url, routes).await?;
    }
    let (mut document, skipped) = caddy::render(&routes, &config.options);
    if waker.is_some() {
        caddy::enable_host_metrics(&mut document);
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
    let (client, mut notified) = contract::listen(&config.database_url).await?;
    contract::check(&client).await?;
    client
        .batch_execute(&format!("LISTEN {}", contract::ROUTES_CHANNEL))
        .await
        .map_err(|error| error.to_string())?;

    let http = reqwest::Client::new();
    // LISTEN is active before the first read, so no change can fall between the two.
    loop {
        let loaded = sync_once(&client, &http, config, hosts, waker).await?;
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
        }
    }

    #[test]
    fn scale_to_zero_off_leaves_the_caddy_document_exactly_as_rendered() {
        let routes =
            [Route { host: "a.example.com".into(), upstreams: vec!["10.0.0.1:80".into()] }];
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
}
