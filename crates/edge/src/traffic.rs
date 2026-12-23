// SPDX-License-Identifier: FSL-1.1-ALv2
//! Counts each workload's traffic from Caddy's access log, received as one UDP datagram per
//! request ([`crate::caddy::enable_access_log`]), and writes one row per workload and hour to
//! `engine.traffic` on the edge's own sync passes: no timer and no polling of its own. A lost
//! datagram or the last minute before a restart is acceptable.
//!
//! Memory: a bucket is about 250 bytes plus at most 50 failing paths of 120 bytes, so under
//! 10 KB per workload that had traffic this hour (computed, not measured).

use contract::traffic::{Bucket, KEPT_DAYS};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::net::UdpSocket;
use tokio_postgres::Client;

const DEFAULT_LISTEN: &str = "127.0.0.1:9125";
const HOUR: u64 = 3600;

/// A workload and the start of an hour, in seconds since the epoch.
type Key = (String, u64);

#[derive(Default)]
struct State {
    /// Route host (lowercase, maybe `*.parent`) to workload, as of the last flush.
    hosts: HashMap<String, String>,
    buckets: HashMap<Key, Bucket>,
    dirty: HashSet<Key>,
    /// Keys whose stored row was already added to the bucket (a restart must not overwrite it).
    loaded: HashSet<Key>,
    pruned_at: u64,
}

impl State {
    fn workload_of(&self, host: &str) -> Option<&String> {
        self.hosts.get(host).or_else(|| {
            let (_, parent) = host.split_once('.')?;
            self.hosts.get(&format!("*.{parent}"))
        })
    }

    /// One access log line. Anything that is not one, or names no routed host, is dropped.
    fn record(&mut self, line: &[u8], now: u64) {
        let Ok(entry) = serde_json::from_slice::<Value>(line) else { return };
        let request = &entry["request"];
        let (Some(host), Some(uri), Some(status)) =
            (request["host"].as_str(), request["uri"].as_str(), entry["status"].as_u64())
        else {
            return;
        };
        let host = host.split(':').next().unwrap_or("").to_ascii_lowercase();
        let Some(workload) = self.workload_of(&host) else { return };
        let key = (workload.clone(), now - now % HOUR);
        let ms = entry["duration"].as_f64().unwrap_or(0.0) * 1000.0;
        let bytes = entry["size"].as_u64().unwrap_or(0);
        self.buckets.entry(key.clone()).or_default().record(
            u16::try_from(status).unwrap_or(0),
            ms,
            bytes,
            uri,
        );
        self.dirty.insert(key);
    }
}

#[derive(Clone)]
pub struct Collector {
    addr: SocketAddr,
    state: Arc<Mutex<State>>,
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

impl Collector {
    /// `Ok(None)` when `ENGINE_EDGE_TRAFFIC_LISTEN=off`, or when the port cannot be had (traffic
    /// figures are never a reason not to serve). A non-loopback address is an error: whoever can
    /// send there can forge the figures.
    pub async fn bind_from_env() -> Result<Option<Self>, String> {
        let text =
            std::env::var("ENGINE_EDGE_TRAFFIC_LISTEN").unwrap_or_else(|_| DEFAULT_LISTEN.into());
        if text == "off" {
            return Ok(None);
        }
        let listen: SocketAddr = text.parse().map_err(|_| {
            format!("ENGINE_EDGE_TRAFFIC_LISTEN must be \"off\" or like {DEFAULT_LISTEN}")
        })?;
        if !listen.ip().is_loopback() {
            return Err("ENGINE_EDGE_TRAFFIC_LISTEN must be a loopback address".into());
        }
        match Self::bind(listen).await {
            Ok(collector) => Ok(Some(collector)),
            Err(error) => {
                eprintln!("traffic is not counted, cannot listen on {listen}: {error}");
                Ok(None)
            }
        }
    }

    pub async fn bind(listen: SocketAddr) -> std::io::Result<Self> {
        let socket = UdpSocket::bind(listen).await?;
        let collector = Self { addr: socket.local_addr()?, state: Arc::default() };
        let state = collector.state.clone();
        tokio::spawn(async move {
            // The largest datagram there is; Caddy writes one line per datagram.
            let mut line = vec![0u8; 65536];
            loop {
                match socket.recv(&mut line).await {
                    Ok(length) => lock(&state).record(&line[..length], now()),
                    Err(error) => {
                        eprintln!("traffic listener stopped: {error}");
                        return;
                    }
                }
            }
        });
        Ok(collector)
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// Writes the buckets that changed, forgets past hours and, once an hour, deletes old rows.
    pub async fn flush(&self, client: &Client) -> Result<(), tokio_postgres::Error> {
        let rows = client
            .query("SELECT host, workload_id FROM engine.routes WHERE workload_id IS NOT NULL", &[])
            .await?;
        let dirty: Vec<Key> = {
            let mut state = lock(&self.state);
            state.hosts = rows
                .iter()
                .map(|row| (row.get::<_, String>(0).to_ascii_lowercase(), row.get(1)))
                .collect();
            state.dirty.iter().cloned().collect()
        };
        for key in dirty {
            let seconds = key.1 as f64;
            if !lock(&self.state).loaded.contains(&key) {
                let row = client
                    .query_opt(
                        "SELECT data FROM engine.traffic
                         WHERE workload_id = $1 AND hour = to_timestamp($2)",
                        &[&key.0, &seconds],
                    )
                    .await?;
                let mut state = lock(&self.state);
                if let Some(stored) =
                    row.and_then(|row| serde_json::from_value::<Bucket>(row.get(0)).ok())
                {
                    state.buckets.entry(key.clone()).or_default().merge(&stored);
                }
                state.loaded.insert(key.clone());
            }
            let data = {
                let mut state = lock(&self.state);
                state.dirty.remove(&key);
                state.buckets.get(&key).and_then(|bucket| serde_json::to_value(bucket).ok())
            };
            let Some(data) = data else { continue };
            // A workload deleted meanwhile has no row to hang this on.
            let written = client
                .execute(
                    "INSERT INTO engine.traffic (workload_id, hour, data)
                     SELECT $1, to_timestamp($2), $3
                     WHERE EXISTS (SELECT 1 FROM engine.workloads WHERE id = $1)
                     ON CONFLICT (workload_id, hour) DO UPDATE SET data = EXCLUDED.data",
                    &[&key.0, &seconds, &data],
                )
                .await;
            if let Err(error) = written {
                lock(&self.state).dirty.insert(key);
                return Err(error);
            }
        }
        let current = now() - now() % HOUR;
        let prune = {
            let mut state = lock(&self.state);
            let State { buckets, dirty, loaded, pruned_at, .. } = &mut *state;
            buckets.retain(|key, _| key.1 >= current || dirty.contains(key));
            loaded.retain(|key| key.1 >= current);
            std::mem::replace(pruned_at, current) != current
        };
        if prune {
            let days = i32::try_from(KEPT_DAYS).unwrap_or(8);
            client
                .execute(
                    "DELETE FROM engine.traffic WHERE hour < now() - make_interval(days => $1)",
                    &[&days],
                )
                .await?;
        }
        Ok(())
    }
}

fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_log_line_is_counted_for_the_workload_of_its_host() {
        let mut state = State {
            hosts: HashMap::from([
                ("a.example.com".into(), "app".into()),
                ("*.b.example.com".into(), "wild".into()),
            ]),
            ..State::default()
        };
        let line = |host: &str| {
            format!(
                r#"{{"msg":"handled request","request":{{"host":"{host}","uri":"/x"}},"status":502,"duration":0.5,"size":7}}"#
            )
        };
        state.record(line("A.Example.com:443").as_bytes(), 7300);
        state.record(line("c.b.example.com").as_bytes(), 7300);
        state.record(line("stranger.example.com").as_bytes(), 7300);
        state.record(b"not json", 7300);
        assert_eq!(state.buckets.len(), 2);
        let bucket = &state.buckets[&("app".to_owned(), 7200)];
        assert_eq!((bucket.requests, bucket.s5, bucket.bytes), (1, 1, 7));
        assert_eq!(bucket.percentile(50), Some(500.0));
    }
}
