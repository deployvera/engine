// SPDX-License-Identifier: AGPL-3.0-only
//! Edge: keeps a Caddy server in line with the routing table in `engine.routes`.
//!
//! The table is read once, then re-read whenever Postgres sends `NOTIFY engine_routes`
//! (no polling), plus a slow resync as a safety net that also proves the edge is alive. Each time
//! the whole Caddy configuration is rebuilt and loaded through the admin API, which Caddy applies
//! without dropping connections. The permission endpoint for on-demand TLS lives in [`ask`].

pub mod ask;
pub mod caddy;

use ask::Hosts;
use caddy::{Options, Route};
use std::time::Duration;
use tokio_postgres::Client;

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
/// routes that were valid and loaded.
pub async fn sync_once(
    client: &Client,
    http: &reqwest::Client,
    config: &Config,
    hosts: &Hosts,
) -> Result<usize, String> {
    let routes = load_routes(client).await.map_err(|error| error.to_string())?;
    let (document, skipped) = caddy::render(&routes, &config.options);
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
    let (client, mut notified) = contract::listen(&config.database_url).await?;
    contract::check(&client).await?;
    client
        .batch_execute(&format!("LISTEN {}", contract::ROUTES_CHANNEL))
        .await
        .map_err(|error| error.to_string())?;

    let http = reqwest::Client::new();
    // LISTEN is active before the first read, so no change can fall between the two.
    loop {
        let loaded = sync_once(&client, &http, config, hosts).await?;
        let detail = serde_json::json!({ "routes": loaded });
        if let Err(error) = contract::store::heartbeat(&client, "edge", &detail).await {
            eprintln!("heartbeat failed: {error}");
        }
        match tokio::time::timeout(config.resync, notified.recv()).await {
            Ok(None) => return Err("database connection closed".into()),
            Ok(Some(_)) => while notified.try_recv().is_ok() {}, // coalesce bursts into one sync
            Err(_) => {}
        }
    }
}
