// SPDX-License-Identifier: FSL-1.1-ALv2
//! On-demand TLS end to end: a real Caddy asks the permission endpoint before it signs a
//! certificate. A registered name gets one at the first handshake (from Caddy's own local CA, so
//! no ACME server is needed); a name nobody registered gets none. Needs the same environment as
//! `caddy.rs`, the `openssl` command, and Caddy on the host network (it binds ports 80 and 443).

use edge::ask::Hosts;
use edge::{Config, caddy::Options};
use std::time::Duration;

const REGISTERED: &str = "secure.edge-test.example";
const UNREGISTERED: &str = "stranger.edge-test.example";

/// The names in the certificate the server presents for `name` (Caddy puts them in the
/// subject alternative names, not in a subject), or an empty string when it presents none.
async fn presented_names(name: &str) -> String {
    let output = tokio::process::Command::new("sh")
        .args([
            "-c",
            "openssl s_client -connect 127.0.0.1:443 -servername \"$1\" </dev/null 2>/dev/null \
             | openssl x509 -noout -ext subjectAltName",
            "sh",
            name,
        ])
        .output()
        .await
        .expect("sh and the openssl command are needed for this test");
    String::from_utf8_lossy(&output.stdout).into_owned()
}

#[tokio::test]
async fn certificates_are_issued_only_for_names_the_routing_table_knows() {
    let (Ok(url), Ok(admin)) =
        (std::env::var("ENGINE_TEST_DATABASE_URL"), std::env::var("ENGINE_TEST_CADDY_ADMIN_URL"))
    else {
        eprintln!("database or caddy admin URL not set, skipped");
        return;
    };
    let mut db = contract::connect(&url).await.unwrap();
    contract::migrate(&mut db).await.unwrap();
    db.execute(
        "INSERT INTO engine.routes (host, upstreams) VALUES ($1, ARRAY['127.0.0.1:9']::text[])
         ON CONFLICT (host) DO NOTHING",
        &[&REGISTERED],
    )
    .await
    .unwrap();

    let hosts = Hosts::default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ask_url = format!("http://{}/ask", listener.local_addr().unwrap());
    tokio::spawn(axum::serve(listener, edge::ask::router(hosts.clone())).into_future());

    let config = Config {
        database_url: url,
        admin_url: admin,
        options: Options {
            listen: vec![":443".into()],
            automatic_https: true,
            on_demand_ask: Some(ask_url.clone()),
            internal_ca: true,
            hop: None,
            ..Default::default()
        },
        hop: None,
        resync: Duration::from_secs(60),
    };
    let edge = tokio::spawn(async move { edge::run(&config, &hosts).await });

    // The endpoint answers from the routing table the sync loop has loaded.
    let http = reqwest::Client::new();
    let mut registered = None;
    for _ in 0..100 {
        let answer = http.get(format!("{ask_url}?domain={REGISTERED}")).send().await.unwrap();
        if answer.status().is_success() {
            registered = Some(());
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    registered.expect("the edge never loaded the route");
    let stranger = http.get(format!("{ask_url}?domain={UNREGISTERED}")).send().await.unwrap();
    assert_eq!(stranger.status(), 404);
    let missing = http.get(&ask_url).send().await.unwrap();
    assert_eq!(missing.status(), 404, "a request without a domain is refused");

    // Caddy signs at the first handshake; give it time to load the configuration.
    let mut certificate = String::new();
    for _ in 0..150 {
        certificate = presented_names(REGISTERED).await;
        if !certificate.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert!(
        certificate.contains(REGISTERED),
        "no certificate for the registered name:\n{certificate}"
    );
    assert_eq!(presented_names(UNREGISTERED).await, "", "a stranger must get no certificate");

    db.execute("DELETE FROM engine.routes WHERE host = $1", &[&REGISTERED]).await.unwrap();
    assert!(!edge.is_finished(), "the sync loop must keep running");
    edge.abort();
}
