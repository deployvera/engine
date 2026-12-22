// SPDX-License-Identifier: FSL-1.1-ALv2
//! A `read`/`deploy`/`write` token on the private listener (`ENGINE_TEST_DATABASE_URL`; CI sets
//! it): it works on `dv-*` workloads only, while the loopback listener behaves as always.

use reqwest::{Client, StatusCode};
use serde_json::{Value, json};

const ADMIN: &str = "runtime-scope-admin-0123456789";

struct Api {
    base: String,
    http: Client,
}

impl Api {
    async fn call(
        &self,
        token: &str,
        method: &str,
        path: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let method = reqwest::Method::from_bytes(method.as_bytes()).unwrap();
        let mut request =
            self.http.request(method, format!("{}{path}", self.base)).bearer_auth(token);
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = request.send().await.unwrap();
        let status = response.status();
        let text = response.text().await.unwrap();
        (status, serde_json::from_str(&text).unwrap_or(Value::String(text)))
    }
}

async fn serve(state: api::AppState, private: bool) -> Api {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let router = if private { api::private_router(state) } else { api::router(state) };
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    Api { base, http: Client::new() }
}

fn workload(id: &str) -> Value {
    json!({"id": id, "port": 8080, "replicas": 0,
        "source": {"kind": "git", "url": "https://example.com/app.git"}})
}

#[tokio::test]
async fn a_runtime_token_on_the_private_listener_reaches_dv_workloads_only() {
    let Ok(url) = std::env::var("ENGINE_TEST_DATABASE_URL") else {
        eprintln!("ENGINE_TEST_DATABASE_URL not set, skipped");
        return;
    };
    let mut db = contract::connect(&url).await.unwrap();
    contract::migrate(&mut db).await.unwrap();
    let state = || api::AppState::new(&url, ADMIN, true).unwrap().with_node_capacity(None, None);
    let public = serve(state(), false).await;
    let private = serve(state(), true).await;
    let nonce =
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();

    let mut tokens = Vec::new();
    for (label, scopes) in [
        ("runtime", json!(["read", "deploy", "write"])),
        ("reader", json!(["read"])),
        ("admin", json!(["admin"])),
        ("shadow", json!(["shadow"])),
    ] {
        let body = json!({"name": format!("rt-{label}-{nonce:x}"), "scopes": scopes});
        let (status, created) = public.call(ADMIN, "POST", "/v1/tokens", Some(body)).await;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        tokens.push(created["token"].as_str().unwrap().to_owned());
    }
    let (runtime, reader, admin, shadow) = (&tokens[0], &tokens[1], &tokens[2], &tokens[3]);

    // Workloads made through the loopback listener: one of ours, one of the platform's.
    let ours = format!("dv-{nonce:x}");
    let other = format!("demo-{nonce:x}");
    for id in [&ours, &other] {
        let (status, body) = public.call(ADMIN, "POST", "/v1/workloads", Some(workload(id))).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }
    let (ours_path, other_path) =
        (format!("/v1/workloads/{ours}"), format!("/v1/workloads/{other}"));

    // An admin token (or the bootstrap one) is refused on the private listener.
    for token in [ADMIN, admin.as_str()] {
        let (status, _) = private.call(token, "GET", "/v1/info", None).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }

    // A write token works on dv-*, across the verbs, and is refused anywhere else.
    let (status, _) = private.call(runtime, "GET", &ours_path, None).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = private
        .call(runtime, "PATCH", &ours_path, Some(json!({"spec": {"drain_seconds": 5}})))
        .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = private.call(runtime, "GET", &format!("{ours_path}/env"), None).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = private.call(reader, "GET", &ours_path, None).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = private.call(reader, "PATCH", &ours_path, Some(json!({}))).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let created = format!("dv-{nonce:x}c");
    let (status, body) =
        private.call(runtime, "POST", "/v1/workloads", Some(workload(&created))).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (status, _) =
        private.call(runtime, "DELETE", &format!("/v1/workloads/{created}"), None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    // A runtime token links dv-* databases only, however the application is named.
    let theirs = format!("db-{nonce:x}");
    let create = json!({"id": theirs, "replicas": 0,
                        "spec": {"database": {"engine": "redis", "version": "8"}}});
    let (status, body) = public.call(ADMIN, "POST", "/v1/workloads", Some(create)).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let link = json!({"spec": {"databases": [{"id": theirs, "env": "REDIS_URL"}]}});
    let (status, _) = private.call(runtime, "PATCH", &ours_path, Some(link)).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let create = json!({"id": format!("dv-{nonce:x}l"), "replicas": 0,
                        "spec": {"databases": [{"id": theirs}]}});
    let (status, _) = private.call(runtime, "POST", "/v1/workloads", Some(create)).await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Anything not dv-* is 403 on every route that names it, even when it does not exist.
    for path in [
        other_path.clone(),
        format!("{other_path}/env"),
        format!("{other_path}/logs"),
        format!("{other_path}/releases"),
        format!("/v1/workloads/shadow-{nonce:x}"),
        format!("/v1/workloads/cf-{nonce:x}"),
    ] {
        let (status, _) = private.call(runtime, "GET", &path, None).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{path}");
    }
    for (method, path) in [("POST", "deploy"), ("POST", "restart"), ("POST", "stop")] {
        let (status, _) =
            private.call(runtime, method, &format!("{other_path}/{path}"), Some(json!({}))).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{path}");
    }
    let (status, _) = private.call(runtime, "PATCH", &other_path, Some(json!({}))).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = private.call(runtime, "DELETE", &other_path, None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = private
        .call(runtime, "POST", "/v1/workloads", Some(workload(&format!("demo-new-{nonce:x}"))))
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = private
        .call(runtime, "POST", "/v1/workloads", Some(workload(&format!("shadow-{nonce:x}"))))
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // The list is filtered to dv-*; the loopback list is not.
    let (status, listed) = private.call(runtime, "GET", "/v1/workloads", None).await;
    assert_eq!(status, StatusCode::OK);
    let ids = |list: &Value| -> Vec<String> {
        list.as_array().unwrap().iter().map(|w| w["id"].as_str().unwrap().to_owned()).collect()
    };
    let seen = ids(&listed);
    assert!(seen.contains(&ours) && seen.iter().all(|id| id.starts_with("dv-")), "{seen:?}");
    let (_, everything) = public.call(runtime, "GET", "/v1/workloads", None).await;
    assert!(ids(&everything).contains(&other));

    // Tokens, audit and the shadow report stay closed.
    for path in ["/v1/tokens", "/v1/audit", "/v1/shadow/report"] {
        let (status, _) = private.call(runtime, "GET", path, None).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{path}");
    }
    let (status, _) = private.call(runtime, "POST", "/v1/tokens", Some(json!({}))).await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // The loopback listener keeps today's behaviour: the same token reaches every workload.
    let (status, _) = public.call(runtime, "GET", &other_path, None).await;
    assert_eq!(status, StatusCode::OK);

    // A shadow token is unchanged: its own gate, no dv-* access.
    let (status, _) = private.call(shadow, "GET", &ours_path, None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Refusals are audited.
    let (_, audit) = public.call(ADMIN, "GET", &format!("/v1/audit?workload={other}"), None).await;
    let rows = audit.as_array().or_else(|| audit["entries"].as_array()).unwrap();
    assert!(rows.iter().any(|row| row["status"] == 403), "{audit}");

    for path in [&ours_path, &other_path] {
        let (status, _) = public.call(ADMIN, "DELETE", path, None).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
    }
}
