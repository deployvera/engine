// SPDX-License-Identifier: FSL-1.1-ALv2
//! `spec.database` through the management API and the admin UI (`ENGINE_TEST_DATABASE_URL`; CI
//! sets it): what the engine fills in, what is refused, and that the password comes back nowhere.

use reqwest::{Client, Method, StatusCode, redirect::Policy};
use serde_json::{Value, json};

const TOKEN: &str = "databases-api-key-0123456789";
const PASSWORD: &str = "Pw-9f3kQ_only-in-the-env.7x~";

struct Api {
    base: String,
    http: Client,
    /// Every response body, to search for the password at the end.
    seen: std::cell::RefCell<String>,
}

impl Api {
    async fn call(&self, method: Method, path: &str, body: Value) -> (StatusCode, Value) {
        let request = self.http.request(method, format!("{}{path}", self.base)).bearer_auth(TOKEN);
        let request = if body.is_null() { request } else { request.json(&body) };
        let response = request.send().await.unwrap();
        let status = response.status();
        let text = response.text().await.unwrap();
        self.seen.borrow_mut().push_str(&text);
        (status, serde_json::from_str(&text).unwrap_or(Value::String(text)))
    }
}

#[tokio::test]
async fn a_database_is_filled_in_guarded_and_its_password_is_never_returned() {
    let Ok(url) = std::env::var("ENGINE_TEST_DATABASE_URL") else {
        eprintln!("ENGINE_TEST_DATABASE_URL not set, skipped");
        return;
    };
    let mut db = contract::connect(&url).await.unwrap();
    contract::migrate(&mut db).await.unwrap();
    let state = api::AppState::new(&url, TOKEN, false).unwrap().with_node_capacity(None, None);
    let public = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", public.local_addr().unwrap());
    let router = api::router(state.clone());
    tokio::spawn(async move { axum::serve(public, router).await.unwrap() });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let authority = listener.local_addr().unwrap().to_string();
    let admin = api::admin::router(state, &api::admin::settings(&authority, None).unwrap());
    tokio::spawn(async move { axum::serve(listener, admin).await.unwrap() });
    let http = Client::builder().redirect(Policy::none()).build().unwrap();
    let api = Api { base, http: http.clone(), seen: Default::default() };

    let nonce =
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    let (pg, redis) = (format!("pg{nonce:x}"), format!("rd{nonce:x}"));
    let database = json!({"engine": "postgres", "version": "18"});

    // Refused combinations: nothing is created.
    let spec = |extra: Value| {
        let mut spec = json!({"database": database});
        spec.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        spec
    };
    for body in [
        json!({"spec": spec(json!({})), "hosts": ["db.example.test"]}),
        json!({"spec": spec(json!({})), "port": 8080}),
        json!({"spec": spec(json!({})), "source": {"kind": "image", "image": "postgres:17"}}),
        json!({"spec": spec(json!({"strategy": "compose", "compose": {}}))}),
        json!({"spec": spec(json!({"edge": {"noindex": true}}))}),
        json!({"spec": spec(json!({"client_ip_mode": "transparent"}))}),
        json!({"spec": spec(json!({"read_only": true}))}),
        json!({"spec": spec(json!({"volumes": [{"name": "data", "path": "/x"}]}))}),
        json!({"spec": {"database": {"engine": "postgres", "version": "17"}}}),
        json!({"spec": spec(json!({})), "password": "short"}),
        json!({"spec": spec(json!({})), "password": format!("{PASSWORD} with spaces")}),
        json!({"password": PASSWORD}),
    ] {
        let mut body = body;
        body["id"] = json!(pg);
        body["replicas"] = json!(0);
        let (status, answer) = api.call(Method::POST, "/v1/workloads", body.clone()).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body} {answer}");
    }

    // The engine fills in the rest; a given password is stored, an absent one generated.
    let create = json!({"id": pg, "replicas": 0, "spec": {"database": database},
                        "password": PASSWORD});
    let (status, body) = api.call(Method::POST, "/v1/workloads", create).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["port"], 5432);
    assert_eq!(body["source"], json!({"kind": "image", "image": "postgres:18-alpine"}));
    assert_eq!(body["spec"]["user"], "70:70");
    assert_eq!(body["spec"]["volumes"], json!([{"name": "data", "path": "/var/lib/postgresql"}]));
    let create = json!({"id": redis, "replicas": 0,
                        "spec": {"database": {"engine": "redis", "version": "8"}}});
    let (status, body) = api.call(Method::POST, "/v1/workloads", create).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let env = |id: String| {
        let db = &db;
        async move { contract::store::env_pairs(db, &id).await.unwrap() }
    };
    let mut stored = env(pg.clone()).await;
    stored.sort();
    let pair = |key: &str, value: &str| (key.to_owned(), value.to_owned());
    assert_eq!(
        stored,
        [
            pair("POSTGRES_DB", "postgres"),
            pair("POSTGRES_PASSWORD", PASSWORD),
            pair("POSTGRES_USER", "postgres")
        ]
    );
    let generated = env(redis.clone()).await;
    assert_eq!(generated.len(), 1);
    assert_eq!(generated[0].0, "REDIS_PASSWORD");
    assert_eq!(generated[0].1.len(), 48);

    // The other engines: their own variables, volumes and least memory.
    for (engine, version, port, memory_mb, volumes, keys) in [
        ("mysql", "8.4", 3306, 512, 1, vec!["MYSQL_DATABASE", "MYSQL_ROOT_PASSWORD"]),
        ("mariadb", "11.8", 3306, 512, 1, vec!["MARIADB_DATABASE", "MARIADB_ROOT_PASSWORD"]),
        (
            "mongodb",
            "8.0",
            27017,
            1024,
            2,
            vec!["MONGO_INITDB_ROOT_PASSWORD", "MONGO_INITDB_ROOT_USERNAME"],
        ),
    ] {
        let id = format!("{engine}{nonce:x}");
        let mut create = json!({"id": id, "replicas": 0,
            "spec": {"database": {"engine": engine, "version": version},
                     "limits": {"memory_mb": memory_mb - 1}}});
        let (status, body) = api.call(Method::POST, "/v1/workloads", create.clone()).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        create["spec"].as_object_mut().unwrap().remove("limits");
        let (status, body) = api.call(Method::POST, "/v1/workloads", create).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        assert_eq!(body["port"], port);
        assert_eq!(body["spec"]["user"], "999:999");
        assert_eq!(body["spec"]["limits"]["memory_mb"], memory_mb);
        assert_eq!(body["spec"]["volumes"].as_array().unwrap().len(), volumes);
        let mut stored = env(id.clone()).await;
        stored.sort();
        assert_eq!(stored.iter().map(|(key, _)| key.as_str()).collect::<Vec<_>>(), keys);
        let password = stored.iter().find(|(key, _)| key.ends_with("_PASSWORD")).unwrap();
        assert_eq!(password.1.len(), 48);
        assert!(!api.seen.borrow().contains(&password.1), "{engine}: the password came back");
        let one = format!("/v1/workloads/{id}");
        assert_eq!(api.call(Method::DELETE, &one, Value::Null).await.0, StatusCode::NO_CONTENT);
    }

    // A version or engine change, adding or dropping the database: 409.
    let one = format!("/v1/workloads/{pg}");
    for patch in [
        json!({"spec": {"database": {"engine": "postgres", "version": "16"}}}),
        json!({"spec": {"database": {"engine": "redis", "version": "8"}}}),
        json!({"spec": {}}),
    ] {
        let (status, body) = api.call(Method::PATCH, &one, patch).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
    }
    let plain = format!("{pg}-web");
    let create = json!({"id": plain, "replicas": 0});
    assert_eq!(api.call(Method::POST, "/v1/workloads", create).await.0, StatusCode::CREATED);
    let patch = json!({"spec": {"database": database}});
    let (status, _) = api.call(Method::PATCH, &format!("/v1/workloads/{plain}"), patch).await;
    assert_eq!(status, StatusCode::CONFLICT);
    for patch in [json!({"hosts": ["db.example.test"]}), json!({"port": 80})] {
        let (status, body) = api.call(Method::PATCH, &one, patch).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    }
    // The same database sent back, with other limits, is an ordinary edit.
    let patch = json!({"spec": {"database": database, "limits": {"memory_mb": 1024}}});
    let (status, body) = api.call(Method::PATCH, &one, patch).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["spec"]["user"], "70:70");

    // The engine owns the variables and the image.
    let vars = json!({"vars": {"POSTGRES_PASSWORD": "other-password-123456"}});
    let (status, _) = api.call(Method::PUT, &format!("{one}/env"), vars).await;
    assert_eq!(status, StatusCode::CONFLICT);
    let other = json!({"image": "postgres:16-alpine"});
    let (status, _) = api.call(Method::POST, &format!("{one}/deploy"), other).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(!contract::store::set_sleep_policy(&db, &pg, Some(60)).await.unwrap());

    // Links: only to managed databases, only from applications, one variable each.
    let app = format!("/v1/workloads/{plain}");
    let link = |links: Value| json!({"spec": {"databases": links}});
    for links in [
        json!([{"id": plain}]),
        json!([{"id": "nothing-here"}]),
        json!([{"id": pg}, {"id": pg}]),
        json!([{"id": pg, "env": "PORT"}]),
        json!([{"id": pg, "env": "1X"}]),
        json!([{"id": pg, "env": "URL"}, {"id": redis, "env": "URL"}]),
    ] {
        let (status, body) = api.call(Method::PATCH, &app, link(links.clone())).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{links} {body}");
    }
    let (status, _) = api
        .call(
            Method::PATCH,
            &one,
            json!({"spec": {"database": database,
        "databases": [{"id": redis}]}}),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "a database links to nothing");
    let links = link(json!([{"id": pg, "env": "POSTGRES_URL"}, {"id": redis}]));
    let (status, body) = api.call(Method::PATCH, &app, links).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // A linked database stays; nothing is deleted with it.
    let (status, body) = api.call(Method::DELETE, &one, Value::Null).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(body.to_string().contains(&plain), "the answer names who links it: {body}");
    let (status, body) = api.call(Method::PATCH, &app, link(json!([{"id": redis}]))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(api.call(Method::DELETE, &one, Value::Null).await.0, StatusCode::NO_CONTENT);
    let (status, body) = api.call(Method::DELETE, &app, Value::Null).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "the application goes without asking: {body}");
    let create = json!({"id": pg, "replicas": 0, "spec": {"database": database},
                        "password": PASSWORD});
    assert_eq!(api.call(Method::POST, "/v1/workloads", create).await.0, StatusCode::CREATED);

    // Nothing the API or the admin UI answers holds the password.
    for path in
        [one.clone(), "/v1/workloads".into(), format!("{one}/env"), format!("{one}/releases")]
    {
        assert_eq!(api.call(Method::GET, &path, Value::Null).await.0, StatusCode::OK, "{path}");
    }
    assert_eq!(api.call(Method::GET, "/v1/audit", Value::Null).await.0, StatusCode::OK);
    let login = http
        .post(format!("http://{authority}/login"))
        .header("Content-Type", "application/x-www-form-urlencoded")
        .body(format!("token={TOKEN}"))
        .send()
        .await
        .unwrap();
    let cookie =
        login.headers()["set-cookie"].to_str().unwrap().split(';').next().unwrap().to_owned();
    let page = http
        .get(format!("http://{authority}/workloads/{pg}"))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    let marker = "name=\"csrf\" value=\"";
    let csrf = page.split(marker).nth(1).unwrap().split('"').next().unwrap().to_owned();
    // The admin UI writes single variables; a database's are refused there too.
    for (action, form) in [
        ("set", "key=POSTGRES_PASSWORD&value=other-password-123456&scope=runtime".to_owned()),
        ("remove", format!("key=POSTGRES_PASSWORD&confirm={pg}")),
    ] {
        let response = http
            .post(format!("http://{authority}/workloads/{pg}/env/{action}"))
            .header("Cookie", &cookie)
            .header("Origin", format!("http://{authority}"))
            .header("Content-Type", "application/x-www-form-urlencoded")
            .body(format!("csrf={csrf}&{form}"))
            .send()
            .await
            .unwrap();
        let answer = response.text().await.unwrap();
        api.seen.borrow_mut().push_str(&answer);
    }
    let after = env(pg.clone()).await;
    assert!(after.contains(&pair("POSTGRES_PASSWORD", PASSWORD)), "the admin UI changed it");
    for path in [format!("/workloads/{pg}"), format!("/workloads/{pg}/edit"), "/workloads".into()] {
        let request = http.get(format!("http://{authority}{path}")).header("Cookie", &cookie);
        let response = request.send().await.unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        let page = response.text().await.unwrap();
        api.seen.borrow_mut().push_str(&page);
    }
    {
        let seen = api.seen.borrow();
        assert!(seen.contains("POSTGRES_PASSWORD"), "the names are shown");
        assert!(!seen.contains(PASSWORD) && !seen.contains(&generated[0].1));
    }

    for id in [pg, redis] {
        assert!(contract::store::delete_workload(&db, &id).await.unwrap());
    }
}
