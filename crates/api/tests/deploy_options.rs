// SPDX-License-Identifier: FSL-1.1-ALv2
//! What the API accepts for stateless git apps: base directory and Dockerfile, `nixpacks`, health
//! and build limits, edge options, a repository token on a deploy, and cancelling a release
//! (`ENGINE_TEST_DATABASE_URL`; CI sets it).

use reqwest::{Client, StatusCode};
use serde_json::{Value, json};

const TOKEN: &str = "deploy-options-key-0123456789";
const GIT_TOKEN: &str = "ghs_deploytokensecret0123456789";
const HASH: &str = "$2a$10$N9qo8uLOickgx2ZMRZoMyeIjZAgcfl7p92ldGxad68LJZdL17lhWy";

async fn call(base: &str, method: &str, path: &str, body: Option<Value>) -> (StatusCode, String) {
    let method = reqwest::Method::from_bytes(method.as_bytes()).unwrap();
    let mut request = Client::new().request(method, format!("{base}{path}")).bearer_auth(TOKEN);
    if let Some(body) = body {
        request = request.json(&body);
    }
    let response = request.send().await.unwrap();
    (response.status(), response.text().await.unwrap())
}

#[tokio::test]
async fn git_app_options_are_validated_stored_and_a_release_can_be_cancelled() {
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
    let (id, plain, image) = (format!("g{nonce:x}"), format!("p{nonce:x}"), format!("i{nonce:x}"));

    // Source paths: Coolify's own values are fine; anything that could leave the repository is not.
    let create = |id: &str, source: Value, spec: Value| json!({"id": id, "port": 8080, "source": source, "spec": spec, "replicas": 0});
    let git = |extra: Value| {
        let mut source = json!({"kind": "git", "url": "https://example.com/a.git"});
        source.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        source
    };
    for bad in [
        json!({"base_directory": "../x"}),
        json!({"base_directory": "/a/../../b"}),
        json!({"base_directory": "a//b"}),
        json!({"dockerfile": "/etc/passwd/../../x"}),
        json!({"dockerfile": "..\\x"}),
        json!({"dockerfile": ".git/config"}),
        json!({"base_directory": "a b"}),
        json!({"unknown": "x"}),
    ] {
        let body = create(&id, git(bad.clone()), json!({}));
        let (status, text) = call(&base, "POST", "/v1/workloads", Some(body)).await;
        assert!(status.is_client_error(), "{bad}: {status} {text}");
    }
    let spec = json!({
        "strategy": "nixpacks",
        "health": {"path": "/up", "retries": 5, "start_period_secs": 30},
        "build": {"memory_mb": 2048, "cpus": 2.0},
        "edge": {"noindex": true, "basic_auth": {"username": "admin", "password_hash": HASH}},
    });
    let body = create(&id, git(json!({"base_directory": "/", "dockerfile": "/Dockerfile"})), spec);
    let (status, text) = call(&base, "POST", "/v1/workloads", Some(body)).await;
    assert_eq!(status, StatusCode::CREATED, "{text}");
    let shown: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(shown["spec"]["strategy"], "railpack", "nixpacks is stored and shown as railpack");
    assert_eq!(shown["spec"]["health"]["retries"], 5);
    assert_eq!(shown["spec"]["build"]["memory_mb"], 2048);
    assert_eq!(shown["source"]["dockerfile"], "/Dockerfile");

    // Spec values out of range, a plain password, a plain-http repository with a token.
    for bad in [
        json!({"health": {"retries": 101}}),
        json!({"health": {"start_period_secs": 601}}),
        json!({"build": {"memory_mb": 1}}),
        json!({"build": {"cpus": 1000.0}}),
        json!({"edge": {"basic_auth": {"username": "admin", "password_hash": "secret"}}}),
        json!({"edge": {"basic_auth": {"username": "a:b", "password_hash": HASH}}}),
        json!({"strategy": "buildpacks"}),
    ] {
        let (status, text) =
            call(&base, "PATCH", &format!("/v1/workloads/{id}"), Some(json!({"spec": bad}))).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}: {text}");
    }
    let http = json!({"kind": "git", "url": "http://example.com/a.git"});
    let (status, _) =
        call(&base, "POST", "/v1/workloads", Some(create(&plain, http, json!({})))).await;
    assert_eq!(status, StatusCode::CREATED);
    let image_source = json!({"kind": "image", "image": "busybox:1"});
    let (status, _) =
        call(&base, "POST", "/v1/workloads", Some(create(&image, image_source, json!({})))).await;
    assert_eq!(status, StatusCode::CREATED);

    // `edge.noindex_hosts`: only hosts the workload has; the list is stored and shown.
    let (hid, mine, theirs) = (
        format!("h{nonce:x}"),
        format!("a{nonce:x}.example.com"),
        format!("b{nonce:x}.example.com"),
    );
    let with_hosts = |noindex: Value| {
        let mut body = create(&hid, git(json!({})), json!({"edge": {"noindex_hosts": noindex}}));
        body["hosts"] = json!([mine, theirs]);
        body
    };
    for bad in [json!(["elsewhere.example.com"]), json!(["not a host"])] {
        let (status, text) = call(&base, "POST", "/v1/workloads", Some(with_hosts(bad))).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{text}");
    }
    let too_many: Vec<String> = (0..51).map(|n| format!("h{n}.example.com")).collect();
    let (status, _) = call(&base, "POST", "/v1/workloads", Some(with_hosts(json!(too_many)))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, text) =
        call(&base, "POST", "/v1/workloads", Some(with_hosts(json!([mine.clone()])))).await;
    assert_eq!(status, StatusCode::CREATED, "{text}");
    let shown: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(shown["spec"]["edge"]["noindex_hosts"], json!([mine]));
    // Dropping a host that the list names is refused too.
    let (status, _) = call(
        &base,
        "PATCH",
        &format!("/v1/workloads/{hid}"),
        Some(json!({"hosts": [theirs.clone()]})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = call(&base, "DELETE", &format!("/v1/workloads/{hid}"), None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    // A static site: a directory inside the repository, never with a Dockerfile.
    let sid = format!("s{nonce:x}");
    for (source, spec) in [
        (json!({}), json!({"publish_directory": "../x"})),
        (json!({}), json!({"publish_directory": "a b"})),
        (json!({}), json!({"publish_directory": "dist;id"})),
        (json!({}), json!({"spa": true})),
        (json!({}), json!({"publish_directory": "dist", "strategy": "dockerfile"})),
        (json!({"dockerfile": "/Dockerfile.prod"}), json!({"publish_directory": "dist"})),
    ] {
        let body = create(&sid, git(source), spec.clone());
        let (status, text) = call(&base, "POST", "/v1/workloads", Some(body)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{spec}: {text}");
    }
    let body = create(&sid, git(json!({})), json!({"publish_directory": "/dist", "spa": true}));
    let (status, text) = call(&base, "POST", "/v1/workloads", Some(body)).await;
    assert_eq!(status, StatusCode::CREATED, "{text}");
    let shown: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(shown["spec"]["publish_directory"], "/dist");
    assert_eq!(shown["spec"]["spa"], true);
    // A later source change may not bring a Dockerfile back.
    let patch = json!({"source": git(json!({"dockerfile": "/Dockerfile.prod"}))});
    let (status, _) = call(&base, "PATCH", &format!("/v1/workloads/{sid}"), Some(patch)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = call(&base, "DELETE", &format!("/v1/workloads/{sid}"), None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    // Deploy commands, www redirect, Dockerfile target and tags.
    let nid = format!("n{nonce:x}");
    let (bare, www) = (format!("n{nonce:x}.example.com"), format!("www.n{nonce:x}.example.com"));
    let from_image = json!({"kind": "image", "image": "busybox:1"});
    let with = |source: Value, hosts: Value, spec: Value| {
        let mut body = create(&nid, source, spec);
        body["hosts"] = hosts;
        body
    };
    for (source, hosts, spec) in [
        (git(json!({})), json!([bare]), json!({"www_redirect": "www"})),
        (git(json!({})), json!([]), json!({"www_redirect": "www"})),
        (git(json!({})), json!([bare, www]), json!({"www_redirect": "both"})),
        (from_image, json!([]), json!({"dockerfile_target": "runner"})),
        (git(json!({})), json!([]), json!({"dockerfile_target": "--load"})),
        (git(json!({})), json!([]), json!({"strategy": "railpack", "dockerfile_target": "a"})),
        (git(json!({})), json!([]), json!({"pre_deploy": {"command": ""}})),
        (git(json!({})), json!([]), json!({"tags": ["a b"]})),
    ] {
        let body = with(source, hosts, spec.clone());
        let (status, text) = call(&base, "POST", "/v1/workloads", Some(body)).await;
        assert!(status.is_client_error(), "{spec}: {status} {text}");
    }
    let spec = json!({"www_redirect": "non-www", "dockerfile_target": "runner",
        "pre_deploy": {"command": "./migrate", "timeout_seconds": 60}, "tags": ["prod"]});
    let body = with(git(json!({})), json!([bare, www]), spec.clone());
    let (status, text) = call(&base, "POST", "/v1/workloads", Some(body)).await;
    assert_eq!(status, StatusCode::CREATED, "{text}");
    let shown: Value = serde_json::from_str(&text).unwrap();
    for name in ["www_redirect", "dockerfile_target", "pre_deploy", "tags"] {
        assert_eq!(shown["spec"][name], spec[name], "{name}");
    }
    // A cutover changes hosts alone: the stored setting does not hold it back.
    let path = format!("/v1/workloads/{nid}");
    let (status, text) = call(&base, "PATCH", &path, Some(json!({"hosts": [bare]}))).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let patch = json!({"spec": {"www_redirect": "www"}});
    let (status, _) = call(&base, "PATCH", &path, Some(patch)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = call(&base, "DELETE", &path, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    // Custom commands: stored as given, refused where nothing would run them.
    let cid = format!("c{nonce:x}");
    let from_image = json!({"kind": "image", "image": "busybox:1"});
    let database = json!({"database": {"engine": "redis", "version": "8"}, "start_command": "x"});
    for (source, spec) in [
        (Some(from_image.clone()), json!({"build_command": "make"})),
        (Some(from_image.clone()), json!({"install_command": "make"})),
        (Some(git(json!({"dockerfile": "/Dockerfile"}))), json!({"build_command": "make"})),
        (Some(git(json!({}))), json!({"strategy": "dockerfile", "install_command": "make"})),
        (Some(git(json!({}))), json!({"publish_directory": "d", "start_command": "make"})),
        (Some(git(json!({}))), json!({"strategy": "compose", "compose": {}, "build_command": "m"})),
        (Some(git(json!({}))), json!({"start_command": "a\nb"})),
        (None, database),
    ] {
        let mut body = json!({"id": cid, "port": 80, "spec": spec.clone()});
        if let Some(source) = source {
            body["source"] = source;
        } else {
            body.as_object_mut().unwrap().remove("port");
        }
        let (status, text) = call(&base, "POST", "/v1/workloads", Some(body)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{spec}: {text}");
    }
    let odd = r#"echo 'a b' "$(id)"; true"#;
    let spec = json!({"install_command": odd, "build_command": odd, "start_command": odd});
    let body = create(&cid, git(json!({})), spec.clone());
    let (status, text) = call(&base, "POST", "/v1/workloads", Some(body)).await;
    assert_eq!(status, StatusCode::CREATED, "{text}");
    let shown: Value = serde_json::from_str(&text).unwrap();
    for name in ["install_command", "build_command", "start_command"] {
        assert_eq!(shown["spec"][name], odd);
    }
    // A later source change may not leave commands nothing runs.
    let patch = json!({"source": from_image});
    let (status, text) =
        call(&base, "PATCH", &format!("/v1/workloads/{cid}"), Some(patch.clone())).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{text}");
    let patch = json!({"source": patch["source"], "spec": {"start_command": "sleep 1"}});
    let (status, text) = call(&base, "PATCH", &format!("/v1/workloads/{cid}"), Some(patch)).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let (status, _) = call(&base, "DELETE", &format!("/v1/workloads/{cid}"), None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    // The resource pool: one exact form of name, for every kind of workload; a PATCH replaces it.
    let slice = "deployvera-dv0123456789abcdef0123456789abcdef.slice";
    let routes = json!({"file": "compose.yml", "routes": []});
    for (n, (source, spec)) in [
        (Some(git(json!({}))), json!({})),
        (Some(git(json!({}))), json!({"publish_directory": "dist"})),
        (Some(git(json!({}))), json!({"strategy": "compose", "compose": routes})),
        (Some(json!({"kind": "image", "image": "busybox:1"})), json!({})),
        (None, json!({"database": {"engine": "redis", "version": "8"}})),
    ]
    .into_iter()
    .enumerate()
    {
        let pid = format!("p{n}{nonce:x}");
        let mut body = json!({"id": pid, "spec": spec});
        if let Some(source) = source {
            body["source"] = source;
        }
        for bad in ["", "system.slice", "/deployvera.slice", "deployvera-dv0123.slice"] {
            body["spec"]["cgroup_parent"] = json!(bad);
            let (status, text) = call(&base, "POST", "/v1/workloads", Some(body.clone())).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}: {text}");
            assert!(text.contains("cgroup_parent"), "{text}");
        }
        body["spec"]["cgroup_parent"] = json!(slice);
        let (status, text) = call(&base, "POST", "/v1/workloads", Some(body)).await;
        assert_eq!(status, StatusCode::CREATED, "{text}");
        let mut shown: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(shown["spec"]["cgroup_parent"], slice);
        shown["spec"].as_object_mut().unwrap().remove("cgroup_parent");
        let patch = json!({"spec": shown["spec"]});
        let path = format!("/v1/workloads/{pid}");
        let (status, text) = call(&base, "PATCH", &path, Some(patch)).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        assert!(!text.contains("cgroup_parent"), "{text}");
        let (status, _) = call(&base, "DELETE", &path, None).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
    }

    // A token: https git sources only, one printable word.
    let deploy = |id: &str| format!("/v1/workloads/{id}/deploy");
    for (workload, token) in
        [(&plain, GIT_TOKEN), (&image, GIT_TOKEN), (&id, ""), (&id, "has space"), (&id, "a\nb")]
    {
        let (status, text) =
            call(&base, "POST", &deploy(workload), Some(json!({"git_token": token}))).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{workload} {token:?}: {text}");
        assert!(!text.contains(GIT_TOKEN));
    }
    let (status, text) =
        call(&base, "POST", &deploy(&id), Some(json!({"git_token": GIT_TOKEN}))).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{text}");
    assert!(!text.contains(GIT_TOKEN));
    let release = serde_json::from_str::<Value>(&text).unwrap()["id"].as_i64().unwrap();
    let stored: i64 = db
        .query_one(
            "SELECT count(*) FROM engine.release_credentials WHERE release_id = $1",
            &[&release],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(stored, 1);
    for what in [
        format!("/v1/workloads/{id}"),
        format!("/v1/workloads/{id}/releases"),
        format!("/v1/workloads/{id}/releases/{release}"),
        format!("/v1/audit?workload={id}&limit=50"),
    ] {
        let (status, text) = call(&base, "GET", &what, None).await;
        assert_eq!(status, StatusCode::OK, "{what}");
        assert!(!text.contains(GIT_TOKEN), "{what} shows the token");
    }
    let leaked: i64 = db
        .query_one(
            "SELECT (SELECT count(*) FROM engine.releases WHERE row(releases.*)::text LIKE '%' || $1 || '%')
                  + (SELECT count(*) FROM engine.audit_log WHERE row(audit_log.*)::text LIKE '%' || $1 || '%')
                  + (SELECT count(*) FROM engine.workloads WHERE row(workloads.*)::text LIKE '%' || $1 || '%')",
            &[&GIT_TOKEN],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(leaked, 0);

    // Cancel: a queued release stops, its token goes, and asking again answers the same.
    let cancel = format!("/v1/workloads/{id}/releases/{release}/cancel");
    let (status, text) = call(&base, "POST", &cancel, None).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert_eq!(serde_json::from_str::<Value>(&text).unwrap()["status"], "cancelled");
    let (status, text) = call(&base, "POST", &cancel, None).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert_eq!(serde_json::from_str::<Value>(&text).unwrap()["status"], "cancelled");
    let stored: i64 = db
        .query_one(
            "SELECT count(*) FROM engine.release_credentials WHERE release_id = $1",
            &[&release],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(stored, 0, "the token outlived the cancelled release");
    // Not found, another workload's release, a release that already deployed or is a shadow build.
    let (status, _) =
        call(&base, "POST", &format!("/v1/workloads/{id}/releases/999999999/cancel"), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) =
        call(&base, "POST", &format!("/v1/workloads/{plain}/releases/{release}/cancel"), None)
            .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    for (state, kind) in [("deploying", "normal"), ("live", "normal"), ("queued", "shadow")] {
        let other = db
            .query_one(
                "INSERT INTO engine.releases (workload_id, status, kind) VALUES ($1, $2, $3)
                 RETURNING id",
                &[&id, &state, &kind],
            )
            .await
            .unwrap()
            .get::<_, i64>(0);
        let (status, text) =
            call(&base, "POST", &format!("/v1/workloads/{id}/releases/{other}/cancel"), None).await;
        assert_eq!(status, StatusCode::CONFLICT, "{state} {kind}: {text}");
        db.execute("DELETE FROM engine.releases WHERE id = $1", &[&other]).await.unwrap();
    }
    // A building release is cancelled too (the controller then stops the build).
    let building = db
        .query_one(
            "INSERT INTO engine.releases (workload_id, status) VALUES ($1, 'building') RETURNING id",
            &[&id],
        )
        .await
        .unwrap()
        .get::<_, i64>(0);
    let (status, text) =
        call(&base, "POST", &format!("/v1/workloads/{id}/releases/{building}/cancel"), None).await;
    assert_eq!(status, StatusCode::OK, "{text}");

    for workload in [&id, &plain, &image] {
        let (status, _) = call(&base, "DELETE", &format!("/v1/workloads/{workload}"), None).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
    }
}
