// SPDX-License-Identifier: AGPL-3.0-only
//! `engine-edge`: keeps Caddy's configuration in line with the `engine.routes` table.
//!
//! Configuration (environment):
//! - `ENGINE_DATABASE_URL` (required): Postgres holding the engine schema.
//! - `ENGINE_CADDY_ADMIN_URL`: Caddy admin API (default `http://127.0.0.1:2019`).
//! - `ENGINE_EDGE_LISTEN`: comma-separated Caddy listen addresses (default `:80,:443`).
//! - `ENGINE_EDGE_AUTO_HTTPS`: `false` turns off automatic certificates (default on).
//! - `ENGINE_EDGE_ON_DEMAND`: `false` makes Caddy request every route's certificate when the
//!   configuration loads instead of at the first handshake (default on).
//! - `ENGINE_EDGE_ASK_LISTEN`: where the permission endpoint listens (default `127.0.0.1:9123`).
//!   Caddy asks it before requesting a certificate; keep it on loopback.
//! - `ENGINE_EDGE_RESYNC_SECS`: safety-net resync and heartbeat interval (default 60).

use edge::ask::Hosts;
use edge::{Config, caddy::Options};
use std::time::Duration;

const RECONNECT_DELAY: Duration = Duration::from_secs(2);
const DEFAULT_ASK_LISTEN: &str = "127.0.0.1:9123";

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let Ok(database_url) = std::env::var("ENGINE_DATABASE_URL") else {
        eprintln!("ENGINE_DATABASE_URL is not set");
        std::process::exit(2);
    };
    let listen = std::env::var("ENGINE_EDGE_LISTEN").unwrap_or_else(|_| ":80,:443".into());
    let ask_listen =
        std::env::var("ENGINE_EDGE_ASK_LISTEN").unwrap_or_else(|_| DEFAULT_ASK_LISTEN.into());
    let automatic_https = std::env::var("ENGINE_EDGE_AUTO_HTTPS").as_deref() != Ok("false");
    let on_demand =
        automatic_https && std::env::var("ENGINE_EDGE_ON_DEMAND").as_deref() != Ok("false");
    let resync = std::env::var("ENGINE_EDGE_RESYNC_SECS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|seconds| *seconds > 0)
        .unwrap_or(60);
    let config = Config {
        database_url,
        admin_url: std::env::var("ENGINE_CADDY_ADMIN_URL")
            .unwrap_or_else(|_| "http://127.0.0.1:2019".into()),
        options: Options {
            listen: listen.split(',').map(|address| address.trim().to_owned()).collect(),
            automatic_https,
            on_demand_ask: on_demand.then(|| format!("http://{ask_listen}/ask")),
            internal_ca: false,
        },
        resync: Duration::from_secs(resync),
    };
    let hosts = Hosts::default();
    if on_demand {
        let listener = match tokio::net::TcpListener::bind(&ask_listen).await {
            Ok(listener) => listener,
            Err(error) => {
                eprintln!("cannot listen on {ask_listen}: {error}");
                std::process::exit(2);
            }
        };
        eprintln!("certificate permission endpoint on {ask_listen}");
        tokio::spawn(axum::serve(listener, edge::ask::router(hosts.clone())).into_future());
    }
    loop {
        tokio::select! {
            result = edge::run(&config, &hosts) => {
                if let Err(error) = result {
                    eprintln!("edge sync stopped: {error}");
                }
            }
            _ = tokio::signal::ctrl_c() => return,
        }
        tokio::time::sleep(RECONNECT_DELAY).await;
    }
}
