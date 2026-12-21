// SPDX-License-Identifier: AGPL-3.0-only
//! Per-node admission through HTTP against a real Postgres (`ENGINE_TEST_DATABASE_URL`; CI sets
//! it): a change that would push the memory or CPU limits of a node's running workloads past the
//! node's capacity answers 409, shrinking never does, and a stopped workload counts nothing.

use contract::model::{Limits, Source, Spec};
use contract::store::{self, NewWorkload};
use reqwest::{Client, StatusCode};
use serde_json::{Value, json};

const TOKEN: &str = "admission-token-0123456789";

fn nonce() -> u128 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
}

async fn workload(
    db: &tokio_postgres::Client,
    node: &str,
    tag: &str,
    replicas: i32,
    limits: Limits,
) -> String {
    let id = format!("{tag}{:x}", nonce());
    let new = NewWorkload {
        id: id.clone(),
        source: Some(Source::Image { image: "busybox:1".into() }),
        port: Some(8080),
        hosts: vec![],
        spec: Spec { limits, ..Spec::default() },
        replicas,
        node_id: Some(node.to_owned()),
    };
    store::create_workload(db, &new).await.unwrap();
    id
}

#[tokio::test]
async fn limits_beyond_the_node_are_refused_with_409_and_shrinking_is_not() {
    let Ok(url) = std::env::var("ENGINE_TEST_DATABASE_URL") else {
        eprintln!("ENGINE_TEST_DATABASE_URL not set, skipped");
        return;
    };
    let mut db = contract::connect(&url).await.unwrap();
    contract::migrate(&mut db).await.unwrap();
    // Its own node: workloads of other tests (node_id NULL) do not count here.
    let node = format!("n{:x}", nonce());
    db.execute("INSERT INTO engine.nodes (id, address) VALUES ($1, '127.0.0.1')", &[&node])
        .await
        .unwrap();

    // The node's workloads hold 600 MiB and 1.5 CPUs; capacity is 1000 MiB and 2 CPUs.
    let big = Limits { memory_mb: Some(600), cpus: Some(1.5) };
    workload(&db, &node, "a", 1, big).await;
    let stopped = workload(&db, &node, "b", 0, Limits { memory_mb: Some(900), cpus: None }).await;
    let small = workload(&db, &node, "c", 1, Limits { memory_mb: Some(100), cpus: None }).await;

    let state =
        api::AppState::new(&url, TOKEN, true).unwrap().with_node_capacity(Some(1000), Some(2.0));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, api::router(state)).await.unwrap() });
    let http = Client::new();
    let call = |method: &'static str, path: String, body: Option<Value>| {
        let http = http.clone();
        let base = base.clone();
        async move {
            let mut request = http
                .request(reqwest::Method::from_bytes(method.as_bytes()).unwrap(), base + &path)
                .bearer_auth(TOKEN);
            if let Some(body) = body {
                request = request.json(&body);
            }
            let response = request.send().await.unwrap();
            let status = response.status();
            (status, response.text().await.unwrap())
        }
    };

    // 600 + 100 + 500 > 1000: refused, with a message that names the setting.
    let grow = json!({"spec": {"limits": {"memory_mb": 500}}});
    let (status, text) = call("PATCH", format!("/v1/workloads/{small}"), Some(grow)).await;
    assert_eq!(status, StatusCode::CONFLICT, "{text}");
    assert!(text.contains("ENGINE_NODE_MEMORY_MB"), "{text}");
    // 600 + 100 + 300 fits.
    let fits = json!({"spec": {"limits": {"memory_mb": 300}}});
    let (status, text) = call("PATCH", format!("/v1/workloads/{small}"), Some(fits)).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    // CPU: 1.5 + 0.6 > 2.
    let cpu = json!({"spec": {"limits": {"memory_mb": 300, "cpus": 0.6}}});
    let (status, text) = call("PATCH", format!("/v1/workloads/{small}"), Some(cpu)).await;
    assert_eq!(status, StatusCode::CONFLICT, "{text}");
    assert!(text.contains("CPU"), "{text}");
    // The stopped 900 MiB workload counted nothing until now; starting it does not fit.
    let (status, text) = call("POST", format!("/v1/workloads/{stopped}/start"), None).await;
    assert_eq!(status, StatusCode::CONFLICT, "{text}");
    // Shrinking the running one is always allowed.
    let shrink = json!({"spec": {"limits": {"memory_mb": 50}}});
    let (status, text) = call("PATCH", format!("/v1/workloads/{small}"), Some(shrink)).await;
    assert_eq!(status, StatusCode::OK, "{text}");
}
