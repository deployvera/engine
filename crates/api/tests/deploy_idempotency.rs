// SPDX-License-Identifier: AGPL-3.0-only
//! A deploy with a `client_request_id` is idempotent per workload (`ENGINE_TEST_DATABASE_URL`;
//! CI sets it).

use reqwest::{Client, StatusCode};
use serde_json::{Value, json};

const TOKEN: &str = "deploy-idempotency-key-0123456789";

async fn call(base: &str, path: &str, body: Option<Value>) -> (StatusCode, Value) {
    let mut request = Client::new().post(format!("{base}{path}")).bearer_auth(TOKEN);
    if let Some(body) = body {
        request = request.json(&body);
    }
    let response = request.send().await.unwrap();
    let status = response.status();
    (status, response.json().await.unwrap_or(Value::Null))
}

#[tokio::test]
async fn a_repeated_deploy_with_the_same_request_id_returns_the_first_release() {
    let Ok(url) = std::env::var("ENGINE_TEST_DATABASE_URL") else {
        eprintln!("ENGINE_TEST_DATABASE_URL not set, skipped");
        return;
    };
    let mut db = contract::connect(&url).await.unwrap();
    contract::migrate(&mut db).await.unwrap();
    let state = api::AppState::new(&url, TOKEN, true).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, api::router(state)).await.unwrap() });
    let nonce =
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    let (git, other, image) = (format!("g{nonce:x}"), format!("o{nonce:x}"), format!("i{nonce:x}"));
    for (id, source) in [
        (&git, json!({"kind": "git", "url": "https://example.com/a.git"})),
        (&other, json!({"kind": "git", "url": "https://example.com/b.git"})),
        (&image, json!({"kind": "image", "image": "busybox:1"})),
    ] {
        let body = json!({"id": id, "port": 8080, "source": source, "replicas": 0});
        let (status, text) = call(&base, "/v1/workloads", Some(body)).await;
        assert_eq!(status, StatusCode::CREATED, "{text}");
    }
    let count = |id: String| {
        let db = &db;
        async move {
            let row = db
                .query_one("SELECT count(*) FROM engine.releases WHERE workload_id = $1", &[&id])
                .await
                .unwrap();
            row.get::<_, i64>(0)
        }
    };

    for id in [&git, &image] {
        let deploy = format!("/v1/workloads/{id}/deploy");
        let keyed = Some(json!({"client_request_id": "retry-1"}));
        let (status, first) = call(&base, &deploy, keyed.clone()).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{first}");
        let (status, again) = call(&base, &deploy, keyed).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{again}");
        assert_eq!(again["id"], first["id"], "a repeat must not queue another release");
        assert_eq!(count(id.clone()).await, 1);

        // Another key, or none, is a new deploy.
        let (_, second) = call(&base, &deploy, Some(json!({"client_request_id": "retry-2"}))).await;
        assert_ne!(second["id"], first["id"]);
        let (_, plain) = call(&base, &deploy, None).await;
        assert_ne!(plain["id"], first["id"]);
        assert_ne!(plain["id"], second["id"]);
        assert_eq!(count(id.clone()).await, 3);

        // Not a printable word of at most 128 characters.
        for bad in [json!(""), json!("has space"), json!("x".repeat(129)), json!("tab\t")] {
            let (status, _) =
                call(&base, &deploy, Some(json!({"client_request_id": bad.clone()}))).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}");
        }
        assert_eq!(count(id.clone()).await, 3);
    }

    // The key belongs to its workload: the same key elsewhere is a new release there.
    let (status, elsewhere) = call(
        &base,
        &format!("/v1/workloads/{other}/deploy"),
        Some(json!({"client_request_id": "retry-1"})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{elsewhere}");
    assert_eq!(elsewhere["workload_id"], other.as_str());
    assert_eq!(count(other.clone()).await, 1);

    for id in [git, other, image] {
        let _ = db.execute("DELETE FROM engine.workloads WHERE id = $1", &[&id]).await;
    }
}
