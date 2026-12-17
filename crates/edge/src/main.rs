// SPDX-License-Identifier: AGPL-3.0-only
//! `engine-edge`: keeps Caddy's configuration in line with the `engine.routes` table.
//!
//! Configuration (environment):
//! - `ENGINE_DATABASE_URL` (required): Postgres holding the engine schema.
//! - `ENGINE_CADDY_ADMIN_URL`: Caddy admin API (default `http://127.0.0.1:2019`).
//! - `ENGINE_EDGE_LISTEN`: comma-separated Caddy listen addresses (default `:80,:443`).
//! - `ENGINE_EDGE_AUTO_HTTPS`: `false` turns off automatic certificates (default on).

use edge::{Config, caddy::Options};
use std::time::Duration;

const RECONNECT_DELAY: Duration = Duration::from_secs(2);

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let Ok(database_url) = std::env::var("ENGINE_DATABASE_URL") else {
        eprintln!("ENGINE_DATABASE_URL is not set");
        std::process::exit(2);
    };
    let listen = std::env::var("ENGINE_EDGE_LISTEN").unwrap_or_else(|_| ":80,:443".into());
    let config = Config {
        database_url,
        admin_url: std::env::var("ENGINE_CADDY_ADMIN_URL")
            .unwrap_or_else(|_| "http://127.0.0.1:2019".into()),
        options: Options {
            listen: listen.split(',').map(|address| address.trim().to_owned()).collect(),
            automatic_https: std::env::var("ENGINE_EDGE_AUTO_HTTPS").as_deref() != Ok("false"),
        },
    };
    loop {
        tokio::select! {
            result = edge::run(&config) => {
                if let Err(error) = result {
                    eprintln!("edge sync stopped: {error}");
                }
            }
            _ = tokio::signal::ctrl_c() => return,
        }
        tokio::time::sleep(RECONNECT_DELAY).await;
    }
}
