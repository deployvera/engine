// SPDX-License-Identifier: AGPL-3.0-only
//! The `shadow` token scope (`ENGINE_TEST_DATABASE_URL`; CI sets it): what the platform's token may
//! do, what it may not, and the private listener that accepts nothing else.

use reqwest::{Client, StatusCode};
use serde_json::{Value, json};

const ADMIN: &str = "shadow-scope-admin-0123456789";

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

#[tokio::test]
async fn a_shadow_token_does_shadow_work_only_and_the_private_listener_wants_one() {
    let Ok(url) = std::env::var("ENGINE_TEST_DATABASE_URL") else {
        eprintln!("ENGINE_TEST_DATABASE_URL not set, skipped");
        return;
    };
    let mut db = contract::connect(&url).await.unwrap();
    contract::migrate(&mut db).await.unwrap();
    db.execute(
        "DELETE FROM engine.releases WHERE kind = 'shadow' AND status IN ('queued', 'building')",
        &[],
    )
    .await
    .unwrap();
    let state = || api::AppState::new(&url, ADMIN, true).unwrap().with_node_capacity(None, None);
    let public = serve(state(), false).await;
    let private = serve(state(), true).await;
    let nonce =
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();

    let mut tokens = Vec::new();
    for (label, scopes) in [("shadow", json!(["shadow"])), ("reader", json!(["read"]))] {
        let body = json!({"name": format!("scope-{label}-{nonce:x}"), "scopes": scopes});
        let (status, created) = public.call(ADMIN, "POST", "/v1/tokens", Some(body)).await;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        tokens.push(created["token"].as_str().unwrap().to_owned());
    }
    let (shadow, reader) = (&tokens[0], &tokens[1]);
    // The scope stands alone.
    let mixed = json!({"name": format!("scope-mixed-{nonce:x}"), "scopes": ["shadow", "read"]});
    let (status, _) = public.call(ADMIN, "POST", "/v1/tokens", Some(mixed)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // A real workload the shadow token must not see or touch.
    let real = format!("real-{nonce:x}");
    let body = json!({"id": real, "port": 8080, "replicas": 0,
        "source": {"kind": "git", "url": "https://example.com/real.git"}});
    let (status, _) = public.call(ADMIN, "POST", "/v1/workloads", Some(body)).await;
    assert_eq!(status, StatusCode::CREATED);

    // Creating: only a build-only workload named shadow-*.
    let id = format!("shadow-{nonce:x}");
    let source = json!({"kind": "git", "url": "https://example.com/app.git", "ref": "main"});
    let valid = json!({"id": id, "port": 8080, "replicas": 0, "source": source});
    let refused = [
        json!({"id": id, "replicas": 1, "source": source}),
        json!({"id": id, "source": source}),
        json!({"id": id, "replicas": 0, "hosts": ["a.example.com"], "source": source}),
        json!({"id": id, "replicas": 0, "source": {"kind": "git", "url": "http://example.com/a.git"}}),
        json!({"id": id, "replicas": 0, "source": {"kind": "image", "image": "busybox:1"}}),
        json!({"id": id, "replicas": 0}),
        json!({"id": format!("app-{nonce:x}"), "replicas": 0, "source": source}),
    ];
    for body in refused {
        let (status, text) =
            private.call(shadow, "POST", "/v1/workloads", Some(body.clone())).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body} -> {text}");
    }
    let (status, created) = private.call(shadow, "POST", "/v1/workloads", Some(valid)).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");

    // Reading and building its own workload, and the report.
    let one = format!("/v1/workloads/{id}");
    for path in [one.clone(), format!("{one}/releases"), "/v1/shadow/report".to_owned()] {
        let (status, text) = private.call(shadow, "GET", &path, None).await;
        assert_eq!(status, StatusCode::OK, "{path}: {text}");
    }
    let (status, queued) =
        private.call(shadow, "POST", &format!("{one}/shadow-builds"), Some(json!({}))).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{queued}");
    let release = queued["id"].as_i64().unwrap();
    let (status, _) = private.call(shadow, "GET", &format!("{one}/releases/{release}"), None).await;
    assert_eq!(status, StatusCode::OK);
    let patch =
        json!({"source": {"kind": "git", "url": "https://example.com/b.git", "ref": "dev"}});
    let (status, text) = private.call(shadow, "PATCH", &one, Some(patch)).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let (status, text) =
        private.call(shadow, "PATCH", &one, Some(json!({"spec": {"strategy": "railpack"}}))).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    for bad in [
        json!({"replicas": 1}),
        json!({"hosts": ["a.example.com"]}),
        json!({"source": {"kind": "git", "url": "http://example.com/b.git"}}),
        json!({"source": {"kind": "image", "image": "busybox:1"}}),
    ] {
        let (status, text) = private.call(shadow, "PATCH", &one, Some(bad.clone())).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{bad} -> {text}");
    }

    // Nothing else: other endpoints, other workloads, tokens, the audit log.
    let real_one = format!("/v1/workloads/{real}");
    let denied = [
        ("PUT", format!("{one}/env"), Some(json!({"vars": {"A": "b"}}))),
        ("GET", format!("{one}/env"), None),
        ("GET", format!("{one}/logs"), None),
        ("POST", format!("{one}/deploy"), None),
        ("POST", format!("{one}/start"), None),
        ("POST", format!("{one}/restart"), None),
        ("POST", format!("{one}/rollback"), None),
        ("GET", "/v1/workloads".to_owned(), None),
        ("GET", "/v1/tokens".to_owned(), None),
        ("POST", "/v1/tokens".to_owned(), Some(json!({"name": "x", "scopes": ["admin"]}))),
        ("GET", "/v1/audit".to_owned(), None),
        ("GET", real_one.clone(), None),
        ("GET", format!("{real_one}/releases"), None),
        ("PATCH", real_one.clone(), Some(json!({"source": source}))),
        ("DELETE", real_one.clone(), None),
        ("POST", format!("{real_one}/shadow-builds"), Some(json!({}))),
    ];
    for (method, path, body) in denied {
        let (status, text) = private.call(shadow, method, &path, body).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method} {path}: {text}");
    }
    // A workload that stops being a shadow workload (here: it gets a host) is out of reach.
    let routed = json!({"hosts": ["routed.example.com"]});
    let (status, _) = public.call(ADMIN, "PATCH", &one, Some(routed)).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = private.call(shadow, "GET", &one, None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = public.call(ADMIN, "PATCH", &one, Some(json!({"hosts": []}))).await;
    assert_eq!(status, StatusCode::OK);

    // The private listener refuses the admin token; a read token is a runtime token there and
    // sees dv-* workloads only (`runtime_scope.rs`); the loopback one still serves the shadow token
    // (it is just another scoped token there).
    let (status, _) = private.call(ADMIN, "GET", "/v1/info", None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = private.call(reader, "GET", &real_one, None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = public.call(shadow, "GET", &one, None).await;
    assert_eq!(status, StatusCode::OK);

    // Audited like any other token.
    let (status, audit) =
        public.call(ADMIN, "GET", &format!("/v1/audit?workload={id}"), None).await;
    assert_eq!(status, StatusCode::OK);
    let rows = audit.as_array().or_else(|| audit["entries"].as_array()).unwrap();
    assert!(rows.iter().any(|row| row["method"] == "POST" && row["status"] == 202), "{audit}");
    assert!(rows.iter().any(|row| row["status"] == 403), "{audit}");

    let (status, _) = private.call(shadow, "DELETE", &one, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _) = public.call(ADMIN, "DELETE", &real_one, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
}
