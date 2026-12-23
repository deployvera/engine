// SPDX-License-Identifier: FSL-1.1-ALv2
//! End to end: Postgres routes -> engine-edge sync -> a real Caddy -> a fake upstream.
//! Runs only when `ENGINE_TEST_DATABASE_URL` and `ENGINE_TEST_CADDY_ADMIN_URL` are set (CI does).
//! Caddy must run on the host network so it can reach 127.0.0.1 upstreams and bind port 8080.

use edge::{Config, caddy::Options};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const LISTEN_PORT: u16 = 8080;
const BODY: &str = "hello upstream";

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

async fn served(http: &reqwest::Client, host: &str) -> bool {
    let request = http.get(format!("http://127.0.0.1:{LISTEN_PORT}/")).header("Host", host);
    match request.send().await {
        Ok(response) => {
            response.status().is_success() && response.text().await.is_ok_and(|b| b == BODY)
        }
        Err(_) => false,
    }
}

async fn wait_until_served(http: &reqwest::Client, host: &str) {
    for _ in 0..300 {
        if served(http, host).await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("{host} was not served through caddy within 15 s");
}

#[tokio::test]
async fn serves_routes_written_to_postgres_and_follows_notifications() {
    let (Ok(url), Ok(admin)) =
        (std::env::var("ENGINE_TEST_DATABASE_URL"), std::env::var("ENGINE_TEST_CADDY_ADMIN_URL"))
    else {
        eprintln!("database or caddy admin URL not set, skipped");
        return;
    };
    let mut db = contract::connect(&url).await.unwrap();
    contract::migrate(&mut db).await.unwrap();
    let upstream = format!("127.0.0.1:{}", spawn_upstream().await);

    let config = Config {
        database_url: url,
        admin_url: admin,
        options: Options {
            listen: vec![format!(":{LISTEN_PORT}")],
            automatic_https: false,
            on_demand_ask: None,
            internal_ca: false,
            hop: None,
            ..Default::default()
        },
        hop: None,
        resync: Duration::from_secs(60),
    };
    let hosts = edge::ask::Hosts::default();
    let edge = tokio::spawn(async move { edge::run(&config, &hosts).await });

    let http = reqwest::Client::new();
    let (first, second) = ("first.edge-test.example", "second.edge-test.example");
    let insert = "INSERT INTO engine.routes (host, upstreams) VALUES ($1, ARRAY[$2]::text[])";

    db.execute(insert, &[&first, &upstream]).await.unwrap();
    wait_until_served(&http, first).await;

    // The second route can only appear through the NOTIFY path.
    db.execute(insert, &[&second, &upstream]).await.unwrap();
    wait_until_served(&http, second).await;
    assert!(!served(&http, "unknown.edge-test.example").await, "unknown hosts must not be served");

    // `spec.www_redirect`: a real Caddy answers 308 and keeps path and query.
    let id = format!("redirect{}", std::process::id());
    let bare = format!("{id}.edge-test.example");
    let www = format!("www.{bare}");
    db.execute(
        "INSERT INTO engine.workloads (id, image, hosts, spec)
         VALUES ($1, '', ARRAY[$2, $3]::text[], '{\"www_redirect\": \"www\"}')",
        &[&id, &bare, &www],
    )
    .await
    .unwrap();
    let owned = "INSERT INTO engine.routes (host, upstreams, workload_id)
                 VALUES ($1, ARRAY[$2]::text[], $3)";
    db.execute(owned, &[&bare, &upstream, &id]).await.unwrap();
    db.execute(owned, &[&www, &upstream, &id]).await.unwrap();
    wait_until_served(&http, &www).await;
    let still = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none());
    let answer = still
        .build()
        .unwrap()
        .get(format!("http://127.0.0.1:{LISTEN_PORT}/a/b?c=1&d=%20"))
        .header("Host", &bare)
        .send()
        .await
        .unwrap();
    assert_eq!(answer.status(), 308);
    assert_eq!(answer.headers()["location"], format!("http://{www}/a/b?c=1&d=%20"));
    db.execute("DELETE FROM engine.workloads WHERE id = $1", &[&id]).await.unwrap();

    db.execute("DELETE FROM engine.routes WHERE host = ANY($1)", &[&vec![first, second]])
        .await
        .unwrap();
    assert!(!edge.is_finished(), "the sync loop must keep running");
    edge.abort();
}
