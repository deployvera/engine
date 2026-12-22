// SPDX-License-Identifier: FSL-1.1-ALv2
//! `spec.volumes` through the management API: accepted, returned and refused
//! (`ENGINE_TEST_DATABASE_URL`; CI sets it).

use reqwest::{Client, Method, StatusCode};
use serde_json::{Value, json};

const TOKEN: &str = "volumes-api-key-0123456789";

async fn call(base: &str, method: Method, path: &str, body: Value) -> (StatusCode, Value) {
    let request = Client::new().request(method, format!("{base}{path}")).bearer_auth(TOKEN);
    let response = request.json(&body).send().await.unwrap();
    (response.status(), response.json().await.unwrap_or_default())
}

#[tokio::test]
async fn volumes_are_stored_returned_and_validated() {
    let Ok(url) = std::env::var("ENGINE_TEST_DATABASE_URL") else {
        eprintln!("ENGINE_TEST_DATABASE_URL not set, skipped");
        return;
    };
    let mut db = contract::connect(&url).await.unwrap();
    contract::migrate(&mut db).await.unwrap();
    let state = api::AppState::new(&url, TOKEN, false).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, api::router(state)).await.unwrap() });
    let nonce =
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    let id = format!("vol{nonce:x}");
    let one = format!("/v1/workloads/{id}");
    let volumes = json!([{"name": "data", "path": "/var/lib/postgresql"}]);
    let create = json!({"id": id, "replicas": 0, "spec": {"volumes": volumes}});
    let (status, body) = call(&base, Method::POST, "/v1/workloads", create.clone()).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["spec"]["volumes"], volumes);
    assert!(body.get("uid").is_none(), "{body}");
    let uid =
        || async { contract::store::get_workload(&db, &id).await.unwrap().unwrap().uid.clone() };
    let first = uid().await;
    assert_eq!(first.len(), 36, "{first}");

    // The identity cannot be chosen or changed.
    let forged = "00000000-0000-0000-0000-000000000000";
    let other = json!({"id": format!("{id}b"), "replicas": 0, "uid": forged});
    let (status, body) = call(&base, Method::POST, "/v1/workloads", other).await;
    assert!(status.is_client_error(), "{status} {body}");
    let (status, _) = call(&base, Method::PATCH, &one, json!({"uid": forged})).await;
    assert!(status.is_client_error(), "{status}");

    for (patch, why) in [
        (json!({"replicas": 2}), "replicas"),
        (json!({"spec": {"volumes": [{"name": "data", "path": "/etc"}]}}), "path"),
        (json!({"spec": {"volumes": [{"name": "Data", "path": "/a"}]}}), "name"),
        (json!({"spec": {"strategy": "compose", "compose": {}, "volumes": volumes}}), "compose"),
    ] {
        let (status, body) = call(&base, Method::PATCH, &one, patch).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(body["detail"].as_str().unwrap().contains(why), "{body}");
    }
    let (status, _) = call(
        &base,
        Method::PATCH,
        &one,
        json!({"spec": {"volumes": [{"name": "a", "path": "/a", "source": "/srv"}]}}),
    )
    .await;
    assert!(status.is_client_error(), "a host path is not a field");

    let moved = json!([{"name": "data", "path": "/data"}]);
    let (status, body) =
        call(&base, Method::PATCH, &one, json!({"spec": {"volumes": moved}})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["spec"]["volumes"], moved);
    assert_eq!(uid().await, first, "an edit keeps the identity");
    assert!(contract::store::delete_workload(&db, &id).await.unwrap());
}
