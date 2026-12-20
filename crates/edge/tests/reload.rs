// SPDX-License-Identifier: AGPL-3.0-only
//! Reload benchmark: how long Caddy takes to load the routing table at realistic sizes, and
//! how many requests a reload costs. Needs `ENGINE_TEST_CADDY_ADMIN_URL` (CI sets it) and Caddy on
//! the host network. The numbers are printed (`cargo test -p edge --test reload -- --nocapture`);
//! CI runs it that way and `docs/bench.md` records them. The assertions are loose sanity bounds,
//! not the benchmark's verdict.

use edge::caddy::{self, Options, Route};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const LISTEN_PORT: u16 = 8080;
const BODY: &str = "hello upstream";
const SIZES: [usize; 3] = [100, 1000, 5000];
const LOADS_PER_SIZE: usize = 5;
/// A reload slower than this at 5000 routes would stall every deploy.
const SANE_LOAD: Duration = Duration::from_secs(30);

fn options() -> Options {
    Options {
        listen: vec![format!(":{LISTEN_PORT}")],
        automatic_https: false,
        on_demand_ask: None,
        internal_ca: false,
    }
}

async fn spawn_upstream() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else { return };
            tokio::spawn(async move {
                let mut request = [0u8; 2048];
                let _ = stream.read(&mut request).await;
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{BODY}",
                    BODY.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
            });
        }
    });
    port
}

/// `count` routes, `generation` makes each load differ from the last (Caddy skips a load that
/// changes nothing).
fn routes(count: usize, generation: usize, upstream: &str) -> Vec<Route> {
    (0..count)
        .map(|n| Route {
            host: format!("h{n}-g{}.reload-test.example", if n == 0 { generation } else { 0 }),
            upstreams: vec![upstream.to_owned()],
        })
        .collect()
}

async fn load(http: &reqwest::Client, admin: &str, routes: &[Route]) -> Duration {
    let (document, skipped) = caddy::render(routes, &options());
    assert!(skipped.is_empty());
    let started = Instant::now();
    caddy::apply(http, admin, &document).await.unwrap();
    started.elapsed()
}

#[tokio::test]
async fn reloads_stay_fast_and_do_not_drop_traffic() {
    let Ok(admin) = std::env::var("ENGINE_TEST_CADDY_ADMIN_URL") else {
        eprintln!("caddy admin URL not set, skipped");
        return;
    };
    let http = reqwest::Client::new();
    let upstream = format!("127.0.0.1:{}", spawn_upstream().await);

    // Traffic to a stable route while the table is reloaded again and again.
    let mut table = routes(1000, 0, &upstream);
    table.push(Route {
        host: "stable.reload-test.example".into(),
        upstreams: vec![upstream.clone()],
    });
    load(&http, &admin, &table).await;
    let running = Arc::new(AtomicBool::new(true));
    let (ok, failed) = (Arc::new(AtomicU32::new(0)), Arc::new(AtomicU32::new(0)));
    // A new connection per request: when the old server instance closes an idle keep-alive
    // connection after the handoff, a client reusing it fails, which is the client's race to
    // retry (browsers do) and not a request Caddy dropped.
    let fresh = reqwest::Client::builder().pool_max_idle_per_host(0).build().unwrap();
    let traffic = {
        let (running, ok, failed) = (running.clone(), ok.clone(), failed.clone());
        tokio::spawn(async move {
            while running.load(Ordering::Relaxed) {
                let request = fresh
                    .get(format!("http://127.0.0.1:{LISTEN_PORT}/"))
                    .header("Host", "stable.reload-test.example");
                let good = match request.send().await {
                    Ok(response) => response.status().is_success(),
                    Err(error) => {
                        eprintln!("request failed during a reload: {error:?}");
                        false
                    }
                };
                let counter = if good { &ok } else { &failed };
                counter.fetch_add(1, Ordering::Relaxed);
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
    };
    for generation in 1..=20 {
        let mut table = routes(1000, generation, &upstream);
        table.push(Route {
            host: "stable.reload-test.example".into(),
            upstreams: vec![upstream.clone()],
        });
        load(&http, &admin, &table).await;
    }
    running.store(false, Ordering::Relaxed);
    traffic.await.unwrap();
    let (ok, failed) = (ok.load(Ordering::Relaxed), failed.load(Ordering::Relaxed));
    println!("traffic during 20 reloads of 1000 routes: {ok} ok, {failed} failed");
    assert!(ok > 50, "the traffic loop barely ran ({ok} requests)");
    // Caddy drops the odd request at the handoff (docs/bench.md); more than 2% is a regression.
    assert!(
        failed * 50 < ok + failed,
        "{failed} of {} requests failed while Caddy reloaded",
        ok + failed
    );

    // Load time by table size; the last size stays loaded for the memory reading that follows.
    for size in SIZES {
        let mut times = Vec::new();
        for generation in 0..LOADS_PER_SIZE {
            times.push(load(&http, &admin, &routes(size, 100 + generation, &upstream)).await);
        }
        times.sort();
        println!(
            "reload of {size} routes: min {:?}, median {:?}, max {:?}",
            times[0],
            times[times.len() / 2],
            times[times.len() - 1]
        );
        assert!(times[times.len() - 1] < SANE_LOAD, "{size} routes took {:?}", times.last());
    }
}
