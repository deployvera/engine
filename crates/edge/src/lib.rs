// SPDX-License-Identifier: AGPL-3.0-only
//! Edge: keeps a Caddy server in line with the routing table in `engine.routes`.
//!
//! The table is read once, then re-read whenever Postgres sends `NOTIFY engine_routes`
//! (no polling). Each time the whole Caddy configuration is rebuilt and loaded through the admin
//! API, which Caddy applies without dropping connections.

pub mod caddy;

use caddy::{Options, Route};
use std::future::poll_fn;
use tokio::sync::mpsc::unbounded_channel;
use tokio_postgres::{AsyncMessage, Client, NoTls};

pub struct Config {
    pub database_url: String,
    /// Base URL of Caddy's admin API, e.g. `http://127.0.0.1:2019`.
    pub admin_url: String,
    pub options: Options,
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
) -> Result<usize, String> {
    let routes = load_routes(client).await.map_err(|error| error.to_string())?;
    let (document, skipped) = caddy::render(&routes, &config.options);
    for host in &skipped {
        eprintln!("skipping invalid route: {host:?}");
    }
    caddy::apply(http, &config.admin_url, &document).await?;
    Ok(routes.len() - skipped.len())
}

/// Syncs once, then again after every change notification. Returns when the database
/// connection ends (the caller reconnects).
pub async fn run(config: &Config) -> Result<(), String> {
    let (client, mut connection) =
        tokio_postgres::connect(&config.database_url, NoTls).await.map_err(|e| e.to_string())?;
    let (notify, mut notified) = unbounded_channel::<()>();
    tokio::spawn(async move {
        while let Some(message) = poll_fn(|cx| connection.poll_message(cx)).await {
            match message {
                Ok(AsyncMessage::Notification(_)) => {
                    let _ = notify.send(());
                }
                Ok(_) => {}
                Err(error) => {
                    eprintln!("database connection failed: {error}");
                    break;
                }
            }
        }
    });
    contract::check(&client).await?;
    client
        .batch_execute(&format!("LISTEN {}", contract::ROUTES_CHANNEL))
        .await
        .map_err(|error| error.to_string())?;

    let http = reqwest::Client::new();
    // LISTEN is active before the first read, so no change can fall between the two.
    loop {
        let loaded = sync_once(&client, &http, config).await?;
        eprintln!("routing table synced: {loaded} routes");
        if notified.recv().await.is_none() {
            return Err("database connection closed".into());
        }
        while notified.try_recv().is_ok() {} // coalesce bursts into one sync
    }
}
