// SPDX-License-Identifier: FSL-1.1-ALv2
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
//!   Caddy asks it before requesting a certificate; loopback only (anything else is refused at
//!   start-up, as is a non-loopback `ENGINE_CADDY_ADMIN_URL`).
//! - `ENGINE_EDGE_RESYNC_SECS`: safety-net resync and heartbeat interval (default 60).
//! - `ENGINE_HOP=true`: the transparent hop for workloads with `spec.client_ip_mode =
//!   "transparent"` (docs/prod-install.md, `ops/transparent-ip/`). Needs `ENGINE_HOP_KEY` (32+
//!   characters, a secret). Optional: `ENGINE_HOP_DIR` (default `/var/lib/engine/hop`),
//!   `ENGINE_HOP_STATE` (`/run/engine-hop/ready`), `ENGINE_HOP_STATE_MAX_AGE_SECS` (300),
//!   `ENGINE_HOP_LISTEN` (`127.0.0.1:19280`), `ENGINE_HOP_HEALTH_LISTEN` (`127.0.0.1:19281`);
//!   loopback only. Off: transparent routes answer 503.
//! - `ENGINE_TRUSTED_PROXIES`: comma-separated CIDRs of our own front proxy (Traefik) whose
//!   `X-Forwarded-For` Caddy believes, so apps see the visitor and not the proxy. Header mode
//!   only; default empty (never trust); refused together with `ENGINE_HOP`. Public, `/0` and
//!   very wide ranges are refused unless `ENGINE_TRUSTED_PROXIES_ALLOW_WIDE=1` (`/0` never).
//! - `ENGINE_EDGE_TRAFFIC_LISTEN`: where Caddy's access log is received over UDP for the traffic
//!   figures of each workload (default `127.0.0.1:9125`, loopback only; `off` turns them off).
//! - `ENGINE_SLEEP=true`: scale to zero (docs/scale-to-zero.md). Off by default; when off, no
//!   listener is opened and nothing else changes. `ENGINE_WAKER_LISTEN`: where the waker listens
//!   (default `127.0.0.1:9124`, loopback only).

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
    let admin_url =
        std::env::var("ENGINE_CADDY_ADMIN_URL").unwrap_or_else(|_| "http://127.0.0.1:2019".into());
    // The permission endpoint and Caddy's admin API have no login: loopback only, checked before
    // anything is opened. (The waker checks its own address in `waker::Settings`.)
    if let Err(error) = contract::bind::require_loopback_url("ENGINE_CADDY_ADMIN_URL", &admin_url)
        .and(
            contract::bind::checked_listen(
                "ENGINE_EDGE_ASK_LISTEN",
                &ask_listen,
                contract::bind::Reach::Loopback,
            )
            .map(drop),
        )
    {
        eprintln!("{error}");
        std::process::exit(2);
    }
    let automatic_https = std::env::var("ENGINE_EDGE_AUTO_HTTPS").as_deref() != Ok("false");
    let on_demand =
        automatic_https && std::env::var("ENGINE_EDGE_ON_DEMAND").as_deref() != Ok("false");
    let resync = std::env::var("ENGINE_EDGE_RESYNC_SECS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|seconds| *seconds > 0)
        .unwrap_or(60);
    let hop = match edge::hop::Settings::from_env() {
        Ok(settings) => settings,
        Err(error) => {
            eprintln!("{error}");
            std::process::exit(2);
        }
    };
    // Header mode only: with the hop a trusted range would let the proxy choose the address the
    // hop acts on (see `trusted.rs`), so the two are refused together.
    let trusted_proxies = match edge::trusted::from_env() {
        Ok(ranges) if ranges.is_empty() || hop.is_none() => ranges,
        Ok(_) => {
            eprintln!(
                "ENGINE_TRUSTED_PROXIES must be empty while ENGINE_HOP is on (header mode only)"
            );
            std::process::exit(2);
        }
        Err(error) => {
            eprintln!("{error}");
            std::process::exit(2);
        }
    };
    let config = Config {
        database_url,
        admin_url,
        options: Options {
            listen: listen.split(',').map(|address| address.trim().to_owned()).collect(),
            automatic_https,
            on_demand_ask: on_demand.then(|| format!("http://{ask_listen}/ask")),
            internal_ca: false,
            hop: None,
            trusted_proxies,
        },
        hop,
        resync: Duration::from_secs(resync),
    };
    let hosts = Hosts::default();
    let waker = match edge::waker::Settings::from_env() {
        Ok(settings) => settings,
        Err(error) => {
            eprintln!("{error}");
            std::process::exit(2);
        }
    };
    let waker = match waker {
        None => None,
        Some(settings) => {
            let listener = match tokio::net::TcpListener::bind(settings.listen).await {
                Ok(listener) => listener,
                Err(error) => {
                    eprintln!("cannot listen on {}: {error}", settings.listen);
                    std::process::exit(2);
                }
            };
            eprintln!("waker (scale to zero) on {}", settings.listen);
            let waker = edge::waker::Waker::new(settings.listen.to_string());
            tokio::spawn(axum::serve(listener, waker.router()).into_future());
            Some(waker)
        }
    };
    let traffic = match edge::traffic::Collector::bind_from_env().await {
        Ok(traffic) => traffic,
        Err(error) => {
            eprintln!("{error}");
            std::process::exit(2);
        }
    };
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
            result = edge::run_full(&config, &hosts, waker.as_ref(), traffic.as_ref()) => {
                if let Err(error) = result {
                    eprintln!("edge sync stopped: {error}");
                }
            }
            _ = tokio::signal::ctrl_c() => return,
        }
        tokio::time::sleep(RECONNECT_DELAY).await;
    }
}
