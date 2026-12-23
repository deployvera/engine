// SPDX-License-Identifier: FSL-1.1-ALv2
//! Maintenance mode, redirects, extra headers and the error page against a real Caddy
//! (`ENGINE_TEST_CADDY_ADMIN_URL`, on the host network like the other edge tests).

use contract::edge::{Maintenance, Redirect, ResponseHeader};
use contract::model::Edge;
use edge::caddy::{self, Options, Route};

const PORT: u16 = 18083;

#[tokio::test]
async fn caddy_answers_the_traffic_rules_itself() {
    let Ok(admin) = std::env::var("ENGINE_TEST_CADDY_ADMIN_URL") else {
        eprintln!("caddy admin URL not set, skipped");
        return;
    };
    // Nothing listens on port 9: a request that reaches the proxy gets the error page.
    let route = |host: &str, edge: Edge| Route { edge, ..Route::new(host, &["127.0.0.1:9"]) };
    let routes = [
        route(
            "closed.rules.example",
            Edge { maintenance: Some(Maintenance::default()), ..Edge::default() },
        ),
        route(
            "open.rules.example",
            Edge {
                redirects: vec![
                    Redirect { from: "/old/*".into(), to: "/new".into(), status: 301 },
                    Redirect { from: "/move/*".into(), to: "/*".into(), status: 301 },
                ],
                headers: vec![ResponseHeader { name: "X-Test".into(), value: "1".into() }],
                ..Edge::default()
            },
        ),
    ];
    let options = Options { listen: vec![format!(":{PORT}")], ..Options::default() };
    let (mut document, skipped) = caddy::render(&routes, &options);
    assert!(skipped.is_empty());
    caddy::enable_access_log(&mut document, "127.0.0.1:19125".parse().unwrap());
    let http =
        reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).build().unwrap();
    caddy::apply(&http, &admin, &document).await.unwrap();

    let get = |host: &str, path: &str, accept: &str| {
        http.get(format!("http://127.0.0.1:{PORT}{path}"))
            .header("Host", host)
            .header("Accept", accept)
            .send()
    };
    let closed = get("closed.rules.example", "/", "text/html").await.unwrap();
    assert_eq!(closed.status(), 503);
    assert_eq!(closed.headers()["retry-after"], "300");
    assert!(closed.text().await.unwrap().contains("Bakım çalışması"));
    let api = get("closed.rules.example", "/", "application/json").await.unwrap();
    assert_eq!(api.text().await.unwrap(), "Under maintenance.\n");

    let moved = get("open.rules.example", "/old/a?x=1", "*/*").await.unwrap();
    assert_eq!(moved.status(), 301);
    assert_eq!(moved.headers()["location"], "/new?x=1");
    assert_eq!(moved.headers()["x-test"], "1");
    // The rest is carried, and never turns into another host.
    let carried = get("open.rules.example", "/move//evil.example/a?x=1", "*/*").await.unwrap();
    assert_eq!(carried.headers()["location"], "/evil.example/a?x=1");
    let down = get("open.rules.example", "/", "text/html").await.unwrap();
    assert_eq!(down.status(), 502);
    assert!(down.text().await.unwrap().contains("yanıt vermiyor"));
}
