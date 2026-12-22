// SPDX-License-Identifier: FSL-1.1-ALv2
//! A real Caddy with `ENGINE_TRUSTED_PROXIES`: what the upstream app receives as the visitor.
//! Runs only when `ENGINE_TEST_CADDY_ADMIN_URL` is set (no database needed). Caddy must run on
//! the host network (it dials a 127.0.0.1 upstream and binds its listen port); the test's own requests
//! come from 127.0.0.1, so that is the "front proxy" address.

use edge::caddy::{self, Options, Route};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const LISTEN_PORT: u16 = 18083;
const HOST: &str = "trusted-proxies.edge-test.example";

/// Answers every request with the `X-Forwarded-For` and `X-Real-IP` lines it received.
async fn spawn_echo() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else { return };
            tokio::spawn(async move {
                let mut request = [0u8; 4096];
                let read = stream.read(&mut request).await.unwrap_or(0);
                let text = String::from_utf8_lossy(&request[..read]).to_ascii_lowercase();
                let value = |name: &str| {
                    text.lines()
                        .filter_map(|line| line.strip_prefix(name))
                        .collect::<Vec<_>>()
                        .join("|")
                };
                let body =
                    format!("xff={} xri={}", value("x-forwarded-for: "), value("x-real-ip: "));
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
            });
        }
    });
    port
}

/// Loads a configuration trusting `ranges`, then asks as a client that claims `forwarded`.
async fn seen_by_the_app(admin: &str, upstream: &str, ranges: &[&str]) -> String {
    let options = Options {
        listen: vec![format!(":{LISTEN_PORT}")],
        trusted_proxies: ranges.iter().map(|range| (*range).to_owned()).collect(),
        ..Default::default()
    };
    let (document, _) = caddy::render(&[Route::new(HOST, &[upstream])], &options);
    let http = reqwest::Client::new();
    caddy::apply(&http, admin, &document).await.unwrap();
    let ask = || {
        http.get(format!("http://127.0.0.1:{LISTEN_PORT}/"))
            .header("Host", HOST)
            .header("X-Forwarded-For", "6.6.6.6, 203.0.113.9")
            .header("X-Real-IP", "9.9.9.9")
            .send()
    };
    for _ in 0..100 {
        if let Ok(response) = ask().await {
            return response.text().await.unwrap();
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("caddy did not answer within 5 s");
}

#[tokio::test]
async fn the_visitor_comes_from_a_trusted_proxy_and_never_from_anyone_else() {
    let Ok(admin) = std::env::var("ENGINE_TEST_CADDY_ADMIN_URL") else {
        eprintln!("caddy admin URL not set, skipped");
        return;
    };
    let upstream = format!("127.0.0.1:{}", spawn_echo().await);

    // Default: nobody is trusted. Whatever the client claimed is gone, the peer is the visitor.
    assert_eq!(seen_by_the_app(&admin, &upstream, &[]).await, "xff=127.0.0.1 xri=9.9.9.9");
    // The peer is not in the trusted range: the claim is ignored, and so is its X-Real-IP.
    assert_eq!(
        seen_by_the_app(&admin, &upstream, &["10.0.0.0/8"]).await,
        "xff=127.0.0.1 xri=127.0.0.1"
    );
    // The peer is our front proxy: the visitor is the rightmost address that is not a proxy, the
    // "6.6.6.6" it was handed is dropped.
    assert_eq!(
        seen_by_the_app(&admin, &upstream, &["127.0.0.0/8"]).await,
        "xff=203.0.113.9 xri=203.0.113.9"
    );
}
