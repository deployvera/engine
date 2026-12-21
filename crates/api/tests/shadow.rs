// SPDX-License-Identifier: AGPL-3.0-only
//! Shadow builds through HTTP against a real Postgres (`ENGINE_TEST_DATABASE_URL`; CI sets it). No
//! controller runs, so releases stay queued: this checks what the API accepts, refuses, limits,
//! records, and what the report computes from seeded rows.

use reqwest::{Client, StatusCode};
use serde_json::{Value, json};

const TOKEN: &str = "shadow-token-0123456789";
const SECRET: &str = "s3cr3t-never-in-a-report";

struct Api {
    base: String,
    http: Client,
}

impl Api {
    async fn raw(
        &self,
        token: &str,
        method: &str,
        path: &str,
        body: Option<Value>,
    ) -> reqwest::Response {
        let method = reqwest::Method::from_bytes(method.as_bytes()).unwrap();
        let mut request =
            self.http.request(method, format!("{}{path}", self.base)).bearer_auth(token);
        if let Some(body) = body {
            request = request.json(&body);
        }
        request.send().await.unwrap()
    }

    async fn call_as(
        &self,
        token: &str,
        method: &str,
        path: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let response = self.raw(token, method, path, body).await;
        let status = response.status();
        let text = response.text().await.unwrap();
        (status, serde_json::from_str(&text).unwrap_or(Value::String(text)))
    }

    async fn call(&self, method: &str, path: &str, body: Option<Value>) -> (StatusCode, Value) {
        self.call_as(TOKEN, method, path, body).await
    }
}

async fn start(url: &str) -> String {
    let state = api::AppState::new(url, TOKEN, true).unwrap().with_node_capacity(None, None);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, api::router(state)).await.unwrap() });
    base
}

#[tokio::test]
async fn shadow_builds_are_validated_limited_scoped_audited_and_reported() {
    let Ok(url) = std::env::var("ENGINE_TEST_DATABASE_URL") else {
        eprintln!("ENGINE_TEST_DATABASE_URL not set, skipped");
        return;
    };
    let mut db = contract::connect(&url).await.unwrap();
    contract::migrate(&mut db).await.unwrap();
    // The queue limit counts engine-wide: start from an empty queue.
    db.execute(
        "DELETE FROM engine.releases WHERE kind = 'shadow' AND status IN ('queued', 'building')",
        &[],
    )
    .await
    .unwrap();
    let api = Api { base: start(&url).await, http: Client::new() };
    let nonce =
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();

    // Workloads: one built from git, one from an image, one without a source.
    let git = format!("g{nonce:x}");
    let image = format!("i{nonce:x}");
    let bare = format!("n{nonce:x}");
    let git_source = json!({"kind": "git", "url": "https://example.com/app.git", "ref": "main"});
    let sources = [
        (&git, Some(git_source)),
        (&image, Some(json!({"kind": "image", "image": "busybox:1"}))),
        (&bare, None),
    ];
    for (id, source) in sources {
        let mut body = json!({"id": id, "port": 8080});
        if let Some(source) = source {
            body["source"] = source;
        }
        let (status, created) = api.call("POST", "/v1/workloads", Some(body)).await;
        assert_eq!(status, StatusCode::CREATED, "{created}");
    }
    let secret_env = json!({"vars": {
        "API_KEY": SECRET,
        "NPM_TOKEN": {"value": SECRET, "scope": "build"},
    }});
    let (status, _) = api.call("PUT", &format!("/v1/workloads/{git}/env"), Some(secret_env)).await;
    assert_eq!(status, StatusCode::OK);
    let (_, workload_before) = api.call("GET", &format!("/v1/workloads/{git}"), None).await;

    // Scopes: deploy may queue and read the report; read may only read; write may do neither.
    let make = |label: &str, scopes: Value| {
        let body = json!({"name": format!("{label}-{nonce:x}"), "scopes": scopes});
        let api = &api;
        async move {
            let (status, created) = api.call("POST", "/v1/tokens", Some(body)).await;
            assert_eq!(status, StatusCode::CREATED, "{created}");
            created["token"].as_str().unwrap().to_owned()
        }
    };
    let reader = make("shadow-reader", json!(["read"])).await;
    let deployer = make("shadow-deployer", json!(["read", "deploy"])).await;
    let writer = make("shadow-writer", json!(["write"])).await;
    let queue = format!("/v1/workloads/{git}/shadow-builds");
    for token in [&reader, &writer] {
        let (status, _) = api.call_as(token, "POST", &queue, Some(json!({}))).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }
    let (status, _) = api.call_as(&writer, "GET", "/v1/shadow/report", None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = api.call_as(&reader, "GET", "/v1/shadow/report", None).await;
    assert_eq!(status, StatusCode::OK);
    let anonymous = api.http.get(format!("{}/v1/shadow/report", api.base)).send().await.unwrap();
    assert_eq!(anonymous.status(), StatusCode::UNAUTHORIZED);
    let (status, _) = api.call_as(&reader, "POST", "/v1/shadow/report", None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Validation and the kinds of workload.
    let (status, _) = api.call("POST", "/v1/workloads/nope-0/shadow-builds", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = api.call("POST", &format!("/v1/workloads/{image}/shadow-builds"), None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = api.call("POST", &format!("/v1/workloads/{bare}/shadow-builds"), None).await;
    assert_eq!(status, StatusCode::CONFLICT);
    for bad in [
        json!({"ref": "--upload-pack=x"}),
        json!({"external": {"status": "done", "seconds": 1}}),
        json!({"external": {"status": "failed", "seconds": -1}}),
        json!({"external": {"status": "failed", "seconds": 1e12}}),
        json!({"external": {"status": "failed"}}),
        json!({"external": {"status": "failed", "seconds": 1, "log": "x"}}),
        json!({"surprise": true}),
    ] {
        let (status, body) = api.call("POST", &queue, Some(bad.clone())).await;
        assert!(status.is_client_error(), "{bad} -> {status} {body}");
    }

    // Queueing: no body is fine; the release is a queued shadow release and nothing else changes.
    let (status, first) = api.call_as(&deployer, "POST", &queue, None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{first}");
    assert_eq!(
        (first["kind"].as_str(), first["status"].as_str()),
        (Some("shadow"), Some("queued"))
    );
    let body = json!({"ref": "main", "external": {"status": "finished", "seconds": 42.5}});
    let (status, second) = api.call("POST", &queue, Some(body)).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{second}");
    assert_eq!(second["external"], json!({"status": "finished", "seconds": 42.5}));
    assert_eq!(second["source_ref"], "main");
    let (status, third) = api.call("POST", &queue, Some(json!({}))).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{third}");
    let (_, workload_after) = api.call("GET", &format!("/v1/workloads/{git}"), None).await;
    assert_eq!(workload_after, workload_before, "no replicas, generation or image change");

    // The fourth is refused until the queue drains; the refusal says when to retry.
    let refused = api.raw(TOKEN, "POST", &queue, Some(json!({}))).await;
    assert_eq!(refused.status(), StatusCode::TOO_MANY_REQUESTS);
    assert!(refused.headers().contains_key("retry-after"));
    assert_eq!(refused.headers()["content-type"], "application/problem+json");

    // Releases: one is readable by id, none is in the deploy history.
    let id = first["id"].as_i64().unwrap();
    let (status, shown) =
        api.call("GET", &format!("/v1/workloads/{git}/releases/{id}"), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(shown["kind"], "shadow");
    let (_, history) = api.call("GET", &format!("/v1/workloads/{git}/releases"), None).await;
    assert_eq!(history, json!([]));

    // The audit log has the writes (and the refusal).
    let (_, audit) = api.call("GET", &format!("/v1/audit?workload={git}&limit=50"), None).await;
    let posts: Vec<i64> = audit
        .as_array()
        .unwrap()
        .iter()
        .filter(|entry| entry["path"] == queue.as_str())
        .map(|entry| entry["status"].as_i64().unwrap())
        .collect();
    assert_eq!(posts.iter().filter(|status| **status == 202).count(), 3, "{posts:?}");
    assert!(posts.contains(&429) && posts.contains(&403) && posts.contains(&400));

    // The report, from seeded terminal rows (the queued ones above count as pending only).
    let stamp = db
        .query_one(
            "SELECT to_char(now() AT TIME ZONE 'UTC' - interval '1 second',
                            'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"')",
            &[],
        )
        .await
        .unwrap();
    let since: String = stamp.get(0);
    let long_error = "e".repeat(500);
    // (engine status, external, build seconds, error)
    #[allow(clippy::type_complexity)]
    let seeds: [(&str, Option<Value>, Option<f64>, Option<&str>); 7] = [
        ("shadowed", Some(json!({"status": "finished", "seconds": 100})), Some(80.0), None),
        ("shadowed", Some(json!({"status": "failed", "seconds": 20})), Some(60.0), None),
        ("failed", Some(json!({"status": "failed", "seconds": 30})), None, Some("it broke")),
        (
            "failed",
            Some(json!({"status": "finished", "seconds": 40})),
            None,
            Some(long_error.as_str()),
        ),
        ("shadowed", Some(json!({"status": "cancelled", "seconds": 10})), Some(50.0), None),
        ("shadowed", None, Some(70.0), None),
        ("cancelled", None, None, None),
    ];
    for (status, external, seconds, error) in seeds {
        let stats = seconds.map(|seconds| json!({"seconds": seconds, "strategy": "dockerfile"}));
        db.execute(
            "INSERT INTO engine.releases (workload_id, status, kind, external, build_stats, error, log)
             VALUES ($1, $2, 'shadow', $3, $4, $5, $6)",
            &[&git, &status, &external, &stats, &error, &format!("log with {SECRET}")],
        )
        .await
        .unwrap();
    }
    let (status, report) = api.call("GET", &format!("/v1/shadow/report?since={since}"), None).await;
    assert_eq!(status, StatusCode::OK, "{report}");
    assert_eq!(report["total"], 7);
    assert_eq!(report["engine"], json!({"finished": 4, "failed": 2}));
    assert_eq!(report["pending"], 3);
    assert_eq!(report["compared"], 4);
    assert_eq!(report["parity"], json!({"count": 2, "rate": 0.5}));
    // External seconds: 10, 20, 30, 40, 100 seeded and 42.5 on a queued release.
    assert_eq!(report["median_seconds"], json!({"engine": 65.0, "external": 35.0}));
    let found = report["disagreements"].as_array().unwrap();
    assert_eq!(found.len(), 2, "{report}");
    // Newest first: the long error, then the engine success the other builder failed.
    assert_eq!(found[0]["engine_status"], "failed");
    assert_eq!(found[0]["external_status"], "finished");
    assert_eq!(found[0]["external_seconds"], 40.0);
    assert_eq!(found[0]["workload_id"], git.as_str());
    assert_eq!(found[0]["error"].as_str().unwrap().chars().count(), 300);
    assert_eq!(found[1]["engine_status"], "finished");
    assert_eq!(found[1]["external_status"], "failed");
    assert_eq!(found[1]["engine_seconds"], 60.0);
    assert!(found[1]["error"].is_null());
    assert!(found[0]["release"].as_i64().unwrap() > found[1]["release"].as_i64().unwrap());
    assert!(!report.to_string().contains(SECRET), "variables and logs never leave");

    // The window: nothing is newer than the future; the default and bad values.
    let (status, empty) =
        api.call("GET", "/v1/shadow/report?since=2999-01-01T00:00:00Z", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!((empty["total"].as_i64(), empty["parity"]["rate"].is_null()), (Some(0), true));
    assert!(empty["median_seconds"]["engine"].is_null());
    let (status, default) = api.call("GET", "/v1/shadow/report", None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(default["since"].is_string());
    for bad in ["yesterday", "2026-12-20", "2026-13-45T00:00:00Z", "2026-12-20T10:00:00"] {
        let (status, _) = api.call("GET", &format!("/v1/shadow/report?since={bad}"), None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}");
    }

    for id in [&git, &image, &bare] {
        let (status, _) = api.call("DELETE", &format!("/v1/workloads/{id}"), None).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
    }
}
