// SPDX-License-Identifier: FSL-1.1-ALv2
//! The HTTP contract against a real Postgres (`ENGINE_TEST_DATABASE_URL`; CI sets it). No
//! controller runs here, so releases stay queued: this checks what the API accepts, refuses and
//! records.

use reqwest::{Client, StatusCode};
use serde_json::{Value, json};

const TOKEN: &str = "test-token-0123456789";

async fn start(url: &str) -> String {
    let state = api::AppState::new(url, TOKEN, true).unwrap().with_node_capacity(None, None);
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
        self.call_as(TOKEN, method, path, body).await
    }

    async fn call_as(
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
    // Asked for at the same moment, a host still goes to one workload only.
    for round in 0..5 {
        let wanted = |n: u32| {
            let host = format!("r{round}.{id}.example.test");
            Some(create(&format!("{id}r{round}{n}"), json!({"hosts": [host], "replicas": 0})))
        };
        let answers = futures_util::future::join_all(
            (0..6).map(|n| api.call("POST", "/v1/workloads", wanted(n))),
        )
        .await;
        let created = answers.iter().filter(|(status, _)| *status == StatusCode::CREATED).count();
        assert_eq!(created, 1, "{answers:?}");
    }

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

    // Scheduled tasks: validated, listed, replaced, run by hand once, deleted.
    let tasks = format!("/v1/workloads/{id}/tasks");
    let task = json!({"cron": "*/5 * * * *", "command": "echo hi"});
    for (name, bad) in [
        ("Bad_Name", task.clone()),
        ("t", json!({"cron": "* * * *", "command": "x"})),
        ("t", json!({"cron": "* * * * *", "command": ""})),
        ("t", json!({"cron": "* * * * *", "command": "x", "timeout_seconds": 0})),
    ] {
        let (status, body) = api.call("PUT", &format!("{tasks}/{name}"), Some(bad)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{name} -> {body}");
    }
    let (status, saved) = api.call("PUT", &format!("{tasks}/t"), Some(task)).await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    assert_eq!(
        (saved["enabled"].clone(), saved["timeout_seconds"].clone()),
        (json!(true), json!(300))
    );
    let (_, listed) = api.call("GET", &tasks, None).await;
    assert_eq!(listed, json!([saved]));
    let (status, queued) = api.call("POST", &format!("{tasks}/t/run"), None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{queued}");
    assert_eq!(queued["status"], "queued");
    let (status, _) = api.call("POST", &format!("{tasks}/t/run"), None).await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (_, runs) = api.call("GET", &format!("{tasks}/t/runs"), None).await;
    assert_eq!(runs.as_array().unwrap().len(), 1);
    let (status, _) = api.call("DELETE", &format!("{tasks}/t"), None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    for (method, path) in [("DELETE", "t"), ("POST", "t/run"), ("GET", "t/runs")] {
        let (status, _) = api.call(method, &format!("{tasks}/{path}"), None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{method} {path}");
    }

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

    // Variables can apply to the build only; reserved names cannot be build variables.
    let scoped = json!({"vars": {
        "API_KEY": "s3cr3t-value",
        "NPM_TOKEN": {"value": "tok-build-only", "scope": "build"},
        "SHARED": {"value": "both-places", "scope": "both"},
        "PLAIN_OBJECT": {"value": "runtime-by-default"},
    }});
    let (status, _) = api.call("PUT", &path, Some(scoped)).await;
    assert_eq!(status, StatusCode::OK);
    let (_, keys) = api.call("GET", &path, None).await;
    assert_eq!(keys["keys"], json!(["API_KEY", "NPM_TOKEN", "PLAIN_OBJECT", "SHARED"]));
    let scopes: Vec<(&str, &str)> = keys["vars"]
        .as_array()
        .unwrap()
        .iter()
        .map(|var| (var["key"].as_str().unwrap(), var["scope"].as_str().unwrap()))
        .collect();
    assert_eq!(
        scopes,
        [
            ("API_KEY", "runtime"),
            ("NPM_TOKEN", "build"),
            ("PLAIN_OBJECT", "runtime"),
            ("SHARED", "both")
        ]
    );
    assert!(!keys.to_string().contains("tok-build-only"));
    for bad in [
        json!({"vars": {"PATH": {"value": "/x", "scope": "build"}}}),
        json!({"vars": {"DOCKER_HOST": {"value": "tcp://x", "scope": "both"}}}),
        json!({"vars": {"X": {"value": "v", "scope": "everywhere"}}}),
        json!({"vars": {"X": {"value": "v", "extra": 1}}}),
    ] {
        let (status, _) = api.call("PUT", &path, Some(bad.clone())).await;
        assert!(status.is_client_error(), "{bad}");
    }
    let (status, _) = api.call("PUT", &path, Some(json!({"vars": {"PATH": "/usr/bin"}}))).await;
    assert_eq!(status, StatusCode::OK, "a runtime variable may be named PATH");
    let (status, _) =
        api.call("PUT", &path, Some(json!({"vars": {"API_KEY": "s3cr3t-value"}}))).await;
    assert_eq!(status, StatusCode::OK);

    // PATCH changes the named variables only, all or nothing.
    let change = json!({"set": {"NEW": {"value": "n", "scope": "both"}}, "unset": ["NOT_THERE"]});
    let (status, answer) = api.call("PATCH", &path, Some(change)).await;
    assert_eq!((status, &answer["keys"]), (StatusCode::OK, &json!(["API_KEY", "NEW"])));
    let change = json!({"set": {"NEW": "changed"}, "unset": ["API_KEY"]});
    let (status, answer) = api.call("PATCH", &path, Some(change)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(answer["vars"], json!([{"key": "NEW", "scope": "runtime"}]));
    let full: serde_json::Map<String, Value> =
        (0..256).map(|n| (format!("V{n}"), json!("v"))).collect();
    for bad in [
        json!({"set": {"PORT": "1"}, "unset": ["NEW"]}),
        json!({"set": {"NEW": "x"}, "unset": ["NEW"]}),
        json!({"set": full}),
        json!({"vars": {"NEW": "x"}}),
    ] {
        let (status, _) = api.call("PATCH", &path, Some(bad)).await;
        assert!(status.is_client_error());
    }
    let (_, keys) = api.call("GET", &path, None).await;
    assert_eq!(keys["keys"], json!(["NEW"]));
    let missing = format!("/v1/workloads/{id}-none/env");
    let (status, _) = api.call("PATCH", &missing, Some(json!({"set": {"A": "1"}}))).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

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

#[tokio::test]
async fn scoped_tokens_are_enforced_revocable_and_audited() {
    let Ok(url) = std::env::var("ENGINE_TEST_DATABASE_URL") else {
        eprintln!("ENGINE_TEST_DATABASE_URL not set, skipped");
        return;
    };
    let mut db = contract::connect(&url).await.unwrap();
    contract::migrate(&mut db).await.unwrap();
    let api = Api { base: start(&url).await, http: Client::new() };

    let nonce =
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    let make = |label: &str, scopes: Value| {
        let body = json!({"name": format!("{label}-{nonce:x}"), "scopes": scopes});
        let api = &api;
        async move {
            let (status, created) = api.call("POST", "/v1/tokens", Some(body)).await;
            assert_eq!(status, StatusCode::CREATED, "{created}");
            assert!(created["token"].as_str().unwrap().starts_with("enk_"));
            (created["id"].as_i64().unwrap(), created["token"].as_str().unwrap().to_owned())
        }
    };
    let (reader_id, reader) = make("reader", json!(["read"])).await;
    let (_, deployer) = make("deployer", json!(["read", "deploy"])).await;
    let (_, writer) = make("writer", json!(["write"])).await;
    let (_, builder) = make("builder", json!(["deploy", "write"])).await;

    // Token creation is validated.
    for bad in [
        json!({"name": "x", "scopes": []}),
        json!({"name": "x", "scopes": ["root"]}),
        json!({"name": "Bad Name", "scopes": ["read"]}),
        json!({"name": "bootstrap", "scopes": ["read"]}),
        json!({"name": format!("reader-{nonce:x}"), "scopes": ["read"]}),
    ] {
        let (status, _) = api.call("POST", "/v1/tokens", Some(bad.clone())).await;
        assert!(status == StatusCode::BAD_REQUEST || status == StatusCode::CONFLICT, "{bad}");
    }

    // A reader reads and nothing else.
    let (status, _) = api.call_as(&reader, "GET", "/v1/workloads", None).await;
    assert_eq!(status, StatusCode::OK);
    let (status, body) =
        api.call_as(&reader, "POST", "/v1/workloads", Some(json!({"id": "never"}))).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    for path in ["/v1/tokens", "/v1/audit"] {
        let (status, _) = api.call_as(&reader, "GET", path, None).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{path}");
    }

    // A writer creates but cannot deploy (scopes are independent) and cannot read.
    let id = format!("s{nonce:x}");
    let image = json!({"id": id, "source": {"kind": "image", "image": "busybox:1"}, "port": 8080});
    let (status, created) = api.call_as(&writer, "POST", "/v1/workloads", Some(image)).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let secret = json!({"vars": {"API_KEY": "s3cr3t-audit-value"}});
    let env = format!("/v1/workloads/{id}/env");
    let (status, _) = api.call_as(&writer, "PUT", &env, Some(secret)).await;
    assert_eq!(status, StatusCode::OK);
    let deploy = format!("/v1/workloads/{id}/deploy");
    let (status, _) = api.call_as(&writer, "POST", &deploy, None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = api.call_as(&writer, "GET", &format!("/v1/workloads/{id}"), None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // A deployer deploys but cannot change or delete.
    let (status, _) = api.call_as(&deployer, "POST", &deploy, None).await;
    assert_eq!(status, StatusCode::ACCEPTED);

    // Running another image than the configured one needs write as well (finding 10).
    let other_image = json!({"image": "busybox:2"});
    let (status, _) = api.call_as(&deployer, "POST", &deploy, Some(other_image.clone())).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = api.call_as(&builder, "POST", &deploy, Some(other_image)).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let (status, _) = api.call_as(&builder, "POST", &deploy, None).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let one = format!("/v1/workloads/{id}");
    let (status, _) = api.call_as(&deployer, "PATCH", &one, Some(json!({"port": 9}))).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = api.call_as(&deployer, "DELETE", &one, None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // The list shows usage, never secrets.
    let (_, listed) = api.call("GET", "/v1/tokens", None).await;
    let mine =
        listed.as_array().unwrap().iter().find(|token| token["id"] == reader_id).unwrap().clone();
    assert!(mine["last_used_at"].is_string());
    assert!(!listed.to_string().contains("enk_") && !listed.to_string().contains("token_hash"));

    // Revoking takes effect at once.
    let (status, _) = api.call("DELETE", &format!("/v1/tokens/{reader_id}"), None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _) = api.call_as(&reader, "GET", "/v1/workloads", None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _) = api.call("DELETE", &format!("/v1/tokens/{reader_id}"), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // The audit log names who did what, records refusals, and holds no request bodies.
    let (status, audit) = api.call("GET", &format!("/v1/audit?workload={id}"), None).await;
    assert_eq!(status, StatusCode::OK);
    let entries = audit.as_array().unwrap();
    let has = |actor: &str, method: &str, status: i64| {
        entries.iter().any(|entry| {
            entry["actor"] == format!("{actor}-{nonce:x}")
                && entry["method"] == method
                && entry["status"] == status
        })
    };
    assert!(has("writer", "PUT", 200), "{audit}");
    assert!(has("writer", "POST", 403), "{audit}");
    assert!(has("deployer", "POST", 202), "{audit}");
    assert!(has("deployer", "DELETE", 403), "{audit}");
    assert!(!audit.to_string().contains("s3cr3t-audit-value"));
    let (status, _) = api.call("DELETE", &one, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn wildcard_hosts_cannot_take_over_names_of_other_workloads() {
    let Ok(url) = std::env::var("ENGINE_TEST_DATABASE_URL") else {
        eprintln!("ENGINE_TEST_DATABASE_URL not set, skipped");
        return;
    };
    let mut db = contract::connect(&url).await.unwrap();
    contract::migrate(&mut db).await.unwrap();
    let api = Api { base: start(&url).await, http: Client::new() };

    let nonce =
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    let (p, q) = (format!("p{nonce:x}.example.test"), format!("q{nonce:x}.example.test"));
    let ids: Vec<String> =
        ["w1", "w2", "w3", "w4"].iter().map(|n| format!("{n}{nonce:x}")).collect();
    let create = |id: &str, hosts: Value| json!({"id": id, "source": {"kind": "image", "image": "busybox:1"}, "hosts": hosts});
    let hosts_of = |hosts: Value| json!({ "hosts": hosts });

    // A wildcard over a whole top-level domain or any other public suffix is refused, and so is a
    // public suffix as an exact host.
    for bad in ["*.com", "*.localhost", "*.co.uk", "*.github.io", "*.vercel.app", "co.uk"] {
        let body = create(&ids[0], json!([bad]));
        let (status, _) = api.call("POST", "/v1/workloads", Some(body)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}");
    }

    // A wildcard conflicts with another workload's exact host one label below it, and the other
    // way round; deeper names and the parent itself are not covered.
    let wildcard = format!("*.{p}");
    let (status, body) =
        api.call("POST", "/v1/workloads", Some(create(&ids[0], json!([wildcard])))).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let shop = format!("shop.{p}");
    let (status, _) = api.call("POST", "/v1/workloads", Some(create(&ids[1], json!([shop])))).await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (deep, parent) = (format!("a.b.{p}"), p.clone());
    let (status, body) =
        api.call("POST", "/v1/workloads", Some(create(&ids[1], json!([deep, parent])))).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let one = format!("/v1/workloads/{}", ids[1]);
    let (status, _) = api.call("PATCH", &one, Some(hosts_of(json!([shop])))).await;
    assert_eq!(status, StatusCode::CONFLICT);

    // The same workload may hold the wildcard and a name under it.
    let both = json!([format!("*.{p}"), shop]);
    let (status, body) =
        api.call("PATCH", &format!("/v1/workloads/{}", ids[0]), Some(hosts_of(both))).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // An exact host first, a wildcard over it second.
    let exact = format!("x.{q}");
    let (status, body) =
        api.call("POST", "/v1/workloads", Some(create(&ids[2], json!([exact])))).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let over = format!("*.{q}");
    let (status, _) = api.call("POST", "/v1/workloads", Some(create(&ids[3], json!([over])))).await;
    assert_eq!(status, StatusCode::CONFLICT);

    for id in &ids {
        let _ = api.call("DELETE", &format!("/v1/workloads/{id}"), None).await;
    }
}

#[tokio::test]
async fn image_sources_and_limits_are_checked() {
    let Ok(url) = std::env::var("ENGINE_TEST_DATABASE_URL") else {
        eprintln!("ENGINE_TEST_DATABASE_URL not set, skipped");
        return;
    };
    let mut db = contract::connect(&url).await.unwrap();
    contract::migrate(&mut db).await.unwrap();
    let api = Api { base: start(&url).await, http: Client::new() };

    let nonce =
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    let id = format!("i{nonce:x}");
    let source = |image: &str| json!({"kind": "image", "image": image});
    let local_id = format!("sha256:{}", "0123456789abcdef".repeat(4));
    let refused = [
        "engine/other:1",
        "docker.io/engine/x",
        "registry.example.com/engine/x:2",
        local_id.as_str(),
    ];

    // Creating, changing and deploying with a built or local image is refused (finding 2).
    for image in refused {
        let body = json!({"id": id, "source": source(image)});
        let (status, body) = api.call("POST", "/v1/workloads", Some(body)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{image}: {body}");
    }
    let body = json!({"id": id, "source": source("busybox:1")});
    let (status, body) = api.call("POST", "/v1/workloads", Some(body)).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let one = format!("/v1/workloads/{id}");
    let ghcr = json!({"source": source("ghcr.io/org/app:1.2")});
    let (status, body) = api.call("PATCH", &one, Some(ghcr)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    for image in refused {
        let (status, body) = api.call("PATCH", &one, Some(json!({"source": source(image)}))).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "patch {image}: {body}");
        let deploy = Some(json!({"image": image}));
        let (status, body) = api.call("POST", &format!("{one}/deploy"), deploy).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "deploy {image}: {body}");
    }

    // Limits above the bounds are refused (finding 5).
    for spec in [
        json!({"limits": {"memory_mb": 65537}}),
        json!({"limits": {"memory_mb": 1048576}}),
        json!({"limits": {"cpus": 65}}),
        json!({"limits": {"cpus": 256}}),
    ] {
        let (status, body) = api.call("PATCH", &one, Some(json!({"spec": spec}))).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{spec}: {body}");
    }
    let top = json!({"spec": {"limits": {"memory_mb": 65536, "cpus": 64}}});
    let (status, body) = api.call("PATCH", &one, Some(top)).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (status, _) = api.call("DELETE", &one, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn status_is_healthy_only_while_the_components_report() {
    let Ok(url) = std::env::var("ENGINE_TEST_DATABASE_URL") else {
        eprintln!("ENGINE_TEST_DATABASE_URL not set, skipped");
        return;
    };
    let mut db = contract::connect(&url).await.unwrap();
    contract::migrate(&mut db).await.unwrap();
    let api = Api { base: start(&url).await, http: Client::new() };
    let anonymous = api.http.get(format!("{}/v1/status", api.base)).send().await.unwrap();
    assert_eq!(anonymous.status(), StatusCode::UNAUTHORIZED);

    contract::store::heartbeat(&db, "controller", &json!({"jobs": 0, "docker": true}))
        .await
        .unwrap();
    contract::store::heartbeat(&db, "edge", &json!({"routes": 3})).await.unwrap();
    let (status, body) = api.call("GET", "/v1/status", None).await;
    for check in ["database", "schema", "docker", "controller", "edge"] {
        assert_eq!(body["checks"][check]["ok"], true, "{check}: {body}");
    }
    assert_eq!(body["checks"]["edge"]["detail"], json!({"routes": 3}));
    assert!(body["summary"]["releases"]["queued"].is_number(), "{body}");
    // Docker health is the controller's word: the API itself never touches Docker here.
    assert_eq!((status, &body["healthy"]), (StatusCode::OK, &json!(true)), "{body}");
    contract::store::heartbeat(&db, "controller", &json!({"jobs": 0, "docker": false}))
        .await
        .unwrap();
    let (status, body) = api.call("GET", "/v1/status", None).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(body["checks"]["docker"]["ok"], false);
    assert_eq!(body["checks"]["controller"]["ok"], true);
    contract::store::heartbeat(&db, "controller", &json!({"jobs": 0, "docker": true}))
        .await
        .unwrap();

    // A controller that went quiet makes the engine unhealthy.
    db.execute(
        "UPDATE engine.heartbeats SET seen_at = now() - interval '10 minutes'
         WHERE component = 'controller'",
        &[],
    )
    .await
    .unwrap();
    let (status, body) = api.call("GET", "/v1/status", None).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(body["healthy"], false);
    assert_eq!(body["checks"]["controller"]["ok"], false);
    assert_eq!(body["checks"]["docker"]["ok"], false, "stale heartbeat: docker is unknown");
    assert_eq!(body["checks"]["edge"]["ok"], true);

    // So does an edge that never reported.
    db.execute("DELETE FROM engine.heartbeats WHERE component = 'edge'", &[]).await.unwrap();
    let (status, body) = api.call("GET", "/v1/status", None).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body["checks"]["edge"]["ok"], false);
    assert!(body["checks"]["edge"]["error"].is_string());
}
