// SPDX-License-Identifier: AGPL-3.0-only
//! The HTTP contract against a real Postgres (`ENGINE_TEST_DATABASE_URL`; CI sets it). No
//! controller runs here, so releases stay queued: this checks what the API accepts, refuses and
//! records.

use reqwest::{Client, StatusCode};
use serde_json::{Value, json};

const TOKEN: &str = "test-token-0123456789";

async fn start(url: &str) -> String {
    let state = api::AppState::new(url, TOKEN, true).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, api::router(state)).await.unwrap() });
    base
}

struct Api {
    base: String,
    http: Client,
}

impl Api {
    async fn call(&self, method: &str, path: &str, body: Option<Value>) -> (StatusCode, Value) {
        let method = reqwest::Method::from_bytes(method.as_bytes()).unwrap();
        let mut request =
            self.http.request(method, format!("{}{path}", self.base)).bearer_auth(TOKEN);
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = request.send().await.unwrap();
        let status = response.status();
        let text = response.text().await.unwrap();
        (status, serde_json::from_str(&text).unwrap_or(Value::String(text)))
    }
}

#[tokio::test]
async fn validates_input_queues_releases_and_never_returns_secrets() {
    let Ok(url) = std::env::var("ENGINE_TEST_DATABASE_URL") else {
        eprintln!("ENGINE_TEST_DATABASE_URL not set, skipped");
        return;
    };
    let mut db = contract::connect(&url).await.unwrap();
    contract::migrate(&mut db).await.unwrap();
    let api = Api { base: start(&url).await, http: Client::new() };

    // Authentication.
    let anonymous = api.http.get(format!("{}/v1/info", api.base)).send().await.unwrap();
    assert_eq!(anonymous.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(anonymous.headers()["content-type"], "application/problem+json");
    let wrong = api.http.get(format!("{}/v1/info", api.base)).bearer_auth("nope").send().await;
    assert_eq!(wrong.unwrap().status(), StatusCode::UNAUTHORIZED);
    let health = api.http.get(format!("{}/healthz", api.base)).send().await.unwrap();
    assert_eq!(health.status(), StatusCode::OK);
    let (status, info) = api.call("GET", "/v1/info", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(info["schema_version"], contract::SCHEMA_VERSION);

    // Creating: validation first.
    let nonce =
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    let id = format!("c{nonce:x}");
    let host = format!("{id}.example.test");
    let create = |id: &str, extra: Value| {
        let mut body =
            json!({"id": id, "source": {"kind": "image", "image": "busybox:1"}, "port": 8080});
        body.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        body
    };
    for bad in [
        create("Bad_Id", json!({})),
        create(&id, json!({"port": 70000})),
        create(&id, json!({"hosts": ["not a host"]})),
        create(&id, json!({"replicas": 3})),
        create(&id, json!({"spec": {"health": {"path": "no-slash"}}})),
        create(&id, json!({"source": {"kind": "git", "url": "--upload-pack=x"}})),
    ] {
        let (status, body) = api.call("POST", "/v1/workloads", Some(bad.clone())).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad} -> {body}");
        assert_eq!(body["status"], 400);
    }
    let unknown = json!({"id": id, "surprise": true});
    let (status, _) = api.call("POST", "/v1/workloads", Some(unknown)).await;
    assert!(status.is_client_error());

    // Creating: success, duplicates, host ownership.
    let (status, created) = api
        .call("POST", "/v1/workloads", Some(create(&id, json!({"hosts": [host.to_uppercase()]}))))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert_eq!(created["hosts"], json!([host]));
    assert_eq!(created["generation"], 1);
    assert_eq!(created["image"], "");
    let (status, _) = api.call("POST", "/v1/workloads", Some(create(&id, json!({})))).await;
    assert_eq!(status, StatusCode::CONFLICT);
    let other = format!("{id}b");
    let (status, _) =
        api.call("POST", "/v1/workloads", Some(create(&other, json!({"hosts": [host]})))).await;
    assert_eq!(status, StatusCode::CONFLICT);

    // Reading and changing.
    let (_, listed) = api.call("GET", "/v1/workloads", None).await;
    assert!(listed.as_array().unwrap().iter().any(|w| w["id"] == id.as_str()));
    let (status, patched) =
        api.call("PATCH", &format!("/v1/workloads/{id}"), Some(json!({"port": 9090}))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(patched["port"], 9090);
    assert_eq!(patched["generation"], 2);
    let (status, _) = api.call("GET", "/v1/workloads/does-not-exist", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Environment variables are write-only.
    let path = format!("/v1/workloads/{id}/env");
    let (status, _) = api.call("PUT", &path, Some(json!({"vars": {"PORT": "1"}}))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = api.call("PUT", &path, Some(json!({"vars": {"1BAD": "x"}}))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) =
        api.call("PUT", &path, Some(json!({"vars": {"API_KEY": "s3cr3t-value"}}))).await;
    assert_eq!(status, StatusCode::OK);
    let (_, keys) = api.call("GET", &path, None).await;
    assert_eq!(keys["keys"], json!(["API_KEY"]));
    assert!(!keys.to_string().contains("s3cr3t-value"));

    // Releases: nothing to restart or roll back yet; a deploy queues an image release.
    let (status, _) = api.call("POST", &format!("/v1/workloads/{id}/restart"), None).await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (status, _) = api.call("POST", &format!("/v1/workloads/{id}/rollback"), None).await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (status, _) =
        api.call("POST", &format!("/v1/workloads/{id}/deploy"), Some(json!({"ref": "main"}))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, release) = api.call("POST", &format!("/v1/workloads/{id}/deploy"), None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{release}");
    assert_eq!(release["status"], "built");
    assert_eq!(release["image"], "busybox:1");
    let (_, history) = api.call("GET", &format!("/v1/workloads/{id}/releases"), None).await;
    assert_eq!(history.as_array().unwrap().len(), 1);
    let release_path = format!("/v1/workloads/{id}/releases/{}", release["id"]);
    let (status, detail) = api.call("GET", &release_path, None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(detail["log"].is_string());

    // Stop and start change the desired replicas.
    let (_, stopped) = api.call("POST", &format!("/v1/workloads/{id}/stop"), None).await;
    assert_eq!(stopped["replicas"], 0);
    let (_, started) = api.call("POST", &format!("/v1/workloads/{id}/start"), None).await;
    assert_eq!(started["replicas"], 1);

    // Deleting removes it, with its releases and variables.
    let (status, _) = api.call("DELETE", &format!("/v1/workloads/{id}"), None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _) = api.call("GET", &format!("/v1/workloads/{id}"), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = api.call("DELETE", &format!("/v1/workloads/{id}"), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let leftover = db
        .query_one("SELECT count(*) FROM engine.workload_env WHERE workload_id = $1", &[&id])
        .await
        .unwrap();
    assert_eq!(leftover.get::<_, i64>(0), 0);
}
